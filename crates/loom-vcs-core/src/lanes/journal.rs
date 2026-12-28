//! The save journal of one copy: what hooks report written, kept until a save that read it is published.
//!
//! A hook appends the paths its tool call wrote before it saves, so a save that defers, or a process that dies, leaves
//! them for the next save. A save reads every open entry, captures those paths, and clears what it read only once what
//! it captured is published, or once it found nothing to publish. Every non-empty set is appended, even one already
//! open: a running save may have read that entry, and its clear drops it.
//!
//! The file is `journal` in a directory the backend gives each copy, guarded by `journal.lock`. A clear writes the
//! entries it keeps to a new file and renames it in, so an appender takes the lock first and only then opens `journal`
//! by path, never a file it opened before. The header holds a random id, kept across clears, and the number the next
//! entry takes. A clear drops only entries of the journal its save read, numbered below where that read ended: a
//! journal made again after its header was lost has a new id, so nothing of it is dropped.
//!
//! The header names the boot it was written in, and every entry is CRC-checked: a header from another boot, a torn
//! entry or a lost file reads as `Dirty::Unknown`, so the next save walks the whole copy instead of trusting hints that
//! may be gone. Where the system names its boot, that is all a power cut can do, and a crash of the process leaves
//! what it wrote in the page cache, so the journal flushes nothing. Where it names none, every write is made durable.
//!
//! The lock is waited for until a deadline at most. An append that cannot have it by then leaves a mark instead: a file
//! of its own in `journal.unknown/`, made without the lock, which reads as `Unknown` until a save that read it clears.
//!
//! Missing means unknown. Only a copy's creation makes a journal (`FileJournal::make`), and it only adds one: the
//! marks directory first, then the journal, each only where none is. Nothing else writes a journal or a directory that
//! says "nothing changed": a journal, its directory or its marks directory that is gone reads as `Unknown`, and an
//! append into a directory that is gone writes nothing, since the loss already says as much. The known state comes
//! back only through the save that read the loss and walked the copy: its clear writes the journal again with an
//! `Unknown` in place of what was lost, and makes the marks directory again, so the save after it walks once more and
//! then reads what hooks append.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::hash::BuildHasher as _;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use super::dirty::{Dirty, Touched};
use super::ids::GenId;
use crate::engine::store_git::{durable, locks};
use crate::{Error, Result};

/// The open entries of a journal, as one `Dirty`, and where the read ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenEntries {
    pub dirty: Dirty,
    pub through: Through,
}

/// Where a read of a journal ended: what a clear after it may drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Through {
    /// The journal read, by its id; `None` when it had no whole header.
    pub(crate) journal: Option<u64>,
    /// The number the next entry takes: every entry the read saw is numbered below it.
    pub(crate) below: u64,
    /// The marks the read saw, by file name.
    pub(crate) marks: Vec<String>,
    /// Whether the read found the marks directory gone, so its save walked and its clear may make it again.
    pub(crate) marks_lost: bool,
}

/// Where a copy's save journal lives.
pub trait Journal {
    /// Appends `dirty`; an empty set appends nothing. Paths already open are appended again: a save may have read
    /// the open entry, and its clear drops it.
    fn append(&mut self, dirty: &Dirty) -> Result<()>;
    /// Every entry appended and not cleared yet.
    fn open(&mut self) -> Result<OpenEntries>;
    /// Drops what the read that ended at `through` saw; what was appended since stays open.
    fn clear_through(&mut self, through: &Through) -> Result<()>;
}

const MAGIC: &[u8; 4] = b"lvj1";
const JOURNAL: &str = "journal";
const LOCK: &str = "journal.lock";
const MARKS: &str = "journal.unknown";
const PATHS: u8 = 0;
const UNKNOWN: u8 = 1;
/// The longest boot identifier a header holds.
const BOOT_MAX: usize = 64;

/// A journal in a file of its own.
pub struct FileJournal {
    dir: PathBuf,
    boot: Vec<u8>,
    /// How long the lock is waited for: past it, `Error::Busy`, after an append has left its mark.
    until: Option<Instant>,
}

impl FileJournal {
    /// The journal in `dir`, which must exist, read in the boot the machine is in.
    pub fn at(dir: &Path) -> Self {
        Self::in_boot(dir, &boot_id())
    }

    /// The journal in `dir` as read in the boot `boot`, cut to the length a header holds.
    pub fn in_boot(dir: &Path, boot: &[u8]) -> Self {
        Self { dir: dir.to_path_buf(), boot: boot[..boot.len().min(BOOT_MAX)].to_vec(), until: None }
    }

    /// Waits for the lock until `until` at most; with `None`, as long as it takes.
    pub fn until(self, until: Option<Instant>) -> Self {
        Self { until, ..self }
    }

    /// Makes `dir` and an empty journal in it, for a copy made there; only the copy's creation calls this. A journal
    /// that is not there later, or is empty, was lost, and reads as `Unknown`.
    pub fn make(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(Error::io(dir.display()))?;
        Self::at(dir).made()
    }

    /// Makes an empty journal where this one is, as read in its boot, only adding: under the lock, the marks directory
    /// first and then the journal, each only where none is. A create run again, or finished by a recovery, so leaves
    /// a journal hooks already append to as it is; a death between the two leaves no journal, which reads as unknown.
    pub fn made(self) -> Result<Self> {
        self.locked(|journal| match journal {
            Some(_) => Ok(()),
            None => {
                self.make_marks_dir()?;
                self.replace(random_id(), 0, &[])
            }
        })?
        .ok_or_else(|| Error::NotFound(format!("the journal's directory {}", self.dir.display())))?;
        Ok(self)
    }

    fn path(&self) -> PathBuf {
        self.dir.join(JOURNAL)
    }

    /// Holds the journal's lock while `f` runs on the file now at `journal`, `None` when there is none; nothing is
    /// made. `None` without running `f` when the directory itself is gone, as no lock can be taken there.
    fn locked<T>(&self, f: impl FnOnce(Option<&mut File>) -> Result<T>) -> Result<Option<T>> {
        let lock_path = self.dir.join(LOCK);
        let lock = match OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path) {
            Err(e) if e.kind() == ErrorKind::NotFound && !self.dir.exists() => return Ok(None),
            lock => lock.map_err(Error::io(lock_path.display()))?,
        };
        locks::lock_until(&lock, true, &lock_path, self.until, || {
            Error::Busy(format!("the save journal in {} stayed locked", self.dir.display()))
        })?;
        let path = self.path();
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(mut file) => f(Some(&mut file)).map(Some),
            Err(e) if e.kind() == ErrorKind::NotFound => f(None).map(Some),
            Err(e) => Err(Error::io(path.display())(e)),
        }
    }

    /// The journal as parsed in this boot; a journal that is not there parses as one with no header.
    fn read(&self, file: Option<&mut File>) -> Result<Parsed> {
        let mut bytes = vec![];
        if let Some(file) = file {
            file.seek(SeekFrom::Start(0)).map_err(Error::io(self.path().display()))?;
            file.read_to_end(&mut bytes).map_err(Error::io(self.path().display()))?;
        }
        Ok(Parsed::parse(&bytes, &self.boot))
    }

    /// Writes the whole journal through a new file renamed in. Made durable where the boot is not named, as every
    /// write is there: a later append lands in the renamed file, and lasts only as long as the rename does.
    fn replace(&self, id: u64, next: u64, entries: &[Entry]) -> Result<()> {
        let mut bytes = header(id, next, &self.boot);
        for entry in entries {
            bytes.extend(entry.encode());
        }
        let path = self.path();
        let tmp = self.dir.join(".journal.tmp");
        File::create(&tmp).and_then(|mut file| file.write_all(&bytes)).map_err(Error::io(tmp.display()))?;
        self.sync_file(&tmp)?;
        std::fs::rename(&tmp, &path).map_err(Error::io(path.display()))?;
        self.sync_dir(&self.dir)
    }

    /// What makes a write of the journal durable.
    fn flush(&self) -> Flush {
        if !self.boot.is_empty() {
            Flush::Nothing
        } else if cfg!(target_vendor = "apple") {
            Flush::Barrier
        } else {
            Flush::Sync
        }
    }

    fn sync_file(&self, path: &Path) -> Result<()> {
        match self.flush() {
            Flush::Nothing => Ok(()),
            Flush::Sync => durable::sync_file(path),
            Flush::Barrier => durable::sync_file(path).and_then(|()| durable::barrier(path)),
        }
    }

    fn sync_dir(&self, dir: &Path) -> Result<()> {
        match self.flush() {
            Flush::Nothing => Ok(()),
            Flush::Sync => durable::sync_dir(dir),
            Flush::Barrier => durable::sync_dir(dir).and_then(|()| durable::barrier(dir)),
        }
    }

    /// Leaves a mark that reads as `Unknown` until a save that read it clears it: made without the lock, under a name
    /// no other mark has. The marks directory is made if it is gone, since a mark only adds `Unknown`; a mark is not
    /// left where the journal's directory itself is gone, which reads as `Unknown` already.
    fn mark_unknown(&self) -> Result<()> {
        let dir = self.dir.join(MARKS);
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(Error::io(dir.display())(e)),
            _ => {}
        }
        let mark = dir.join(format!("{:016x}", random_id()));
        File::create_new(&mark).map_err(Error::io(mark.display()))?;
        self.sync_dir(&dir)?;
        self.sync_dir(&self.dir)
    }

    /// Makes the marks directory where it is gone. Only the copy's creation and a clear whose save read it gone call
    /// this: an empty marks directory says no mark was left.
    fn make_marks_dir(&self) -> Result<()> {
        let dir = self.dir.join(MARKS);
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
            made => {
                made.map_err(Error::io(dir.display()))?;
                self.sync_dir(&self.dir)
            }
        }
    }

    /// The marks left so far, by file name; `None` when the marks directory is gone, and a mark with it may be.
    fn marks(&self) -> Result<Option<Vec<String>>> {
        let dir = self.dir.join(MARKS);
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            entries => entries.map_err(Error::io(dir.display()))?,
        };
        let names = entries.map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()));
        names.collect::<std::io::Result<Vec<_>>>().map(Some).map_err(Error::io(dir.display()))
    }

    fn clear_marks(&self, marks: &[String]) -> Result<()> {
        let dir = self.dir.join(MARKS);
        // Marks gone with their directory went with it: there is nothing left to remove.
        if marks.is_empty() || !dir.exists() {
            return Ok(());
        }
        for mark in marks {
            let path = dir.join(mark);
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(Error::io(path.display())(e));
            }
        }
        self.sync_dir(&dir)
    }
}

impl Journal for FileJournal {
    fn append(&mut self, dirty: &Dirty) -> Result<()> {
        if dirty.is_nothing() {
            return Ok(());
        }
        let appended = self.locked(|mut file| {
            let parsed = self.read(file.as_deref_mut())?;
            let number = parsed.next;
            if !parsed.trusted() {
                // What a torn entry or another boot's entries said may be lost: an `Unknown` first makes the next
                // save walk the copy. A journal with no whole header starts again under a new id.
                let id = parsed.id.unwrap_or_else(random_id);
                let mut entries = parsed.entries;
                entries.push(Entry { number, dirty: Dirty::Unknown });
                entries.push(Entry { number: number + 1, dirty: dirty.clone() });
                return self.replace(id, number + 2, &entries);
            }
            // Trusted, so the file is there: a journal that is not parses as torn.
            let (path, file) = (self.path(), file.ok_or_else(|| Error::Bug("a trusted journal with no file".into()))?);
            file.seek(SeekFrom::Start(parsed.end as u64)).map_err(Error::io(path.display()))?;
            file.write_all(&Entry { number, dirty: dirty.clone() }.encode()).map_err(Error::io(path.display()))?;
            self.sync_file(&path)
        });
        match appended {
            Err(Error::Busy(why)) => {
                self.mark_unknown()?;
                Err(Error::Busy(why))
            }
            // A directory that is gone already reads as `Unknown`: nothing to add.
            appended => appended.map(|_| ()),
        }
    }

    fn open(&mut self) -> Result<OpenEntries> {
        let lost = || OpenEntries {
            dirty: Dirty::Unknown,
            through: Through { journal: None, below: 0, marks: vec![], marks_lost: true },
        };
        let read = self.locked(|file| {
            let parsed = self.read(file)?;
            let (dirty, marks, marks_lost) = match self.marks()? {
                Some(marks) if marks.is_empty() => (parsed.dirty(), marks, false),
                Some(marks) => (Dirty::Unknown, marks, false),
                None => (Dirty::Unknown, vec![], true),
            };
            Ok(OpenEntries { dirty, through: Through { journal: parsed.id, below: parsed.next, marks, marks_lost } })
        })?;
        Ok(read.unwrap_or_else(lost))
    }

    fn clear_through(&mut self, through: &Through) -> Result<()> {
        // A directory that is gone has nothing to clear; the next save reads it as `Unknown` and walks.
        self.locked(|file| {
            // The save read the marks directory gone and walked the copy: it may say again that no mark is left.
            if through.marks_lost {
                self.make_marks_dir()?;
            }
            let parsed = self.read(file)?;
            let (id, next, this_boot, torn) = (parsed.id, parsed.next, parsed.this_boot, parsed.torn);
            let read_this = id.is_some() && id == through.journal;
            let count = parsed.entries.len();
            let mut kept: Vec<Entry> =
                parsed.entries.into_iter().filter(|entry| !read_this || entry.number >= through.below).collect();
            if kept.len() == count && this_boot && !torn {
                return Ok(());
            }
            let id = id.unwrap_or_else(random_id);
            // A tear, or a header gone, may have taken an entry appended after the save read the journal, naming a
            // path the save never read: an `Unknown` makes the next save walk. A header from another boot is written
            // again in this one and needs none: a power cut since the save read the journal would have ended the save.
            if torn {
                kept.push(Entry { number: next, dirty: Dirty::Unknown });
                return self.replace(id, next + 1, &kept);
            }
            self.replace(id, next, &kept)
        })?;
        self.clear_marks(&through.marks)
    }
}

/// What makes a write of the journal durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flush {
    /// Nothing: the header names the boot, so after a power cut the journal reads as `Unknown` whatever it lost.
    Nothing,
    /// A plain flush, which reaches the disk there.
    Sync,
    /// A barrier: on macOS only that reaches the disk.
    Barrier,
}

impl fmt::Display for Through {
    /// The journal's id in hex, or `-`; the number below which the read saw every entry; the marks it saw; and
    /// whether it found the marks directory lost or kept.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.journal {
            Some(id) => write!(f, "{id:016x}")?,
            None => f.write_str("-")?,
        }
        write!(f, ":{}:{}:{}", self.below, self.marks.join(","), if self.marks_lost { "lost" } else { "kept" })
    }
}

impl FromStr for Through {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let bad = || Error::Refused(format!("{text:?} is not where a journal read ended"));
        let mut parts = text.split(':');
        let (Some(journal), Some(below), Some(marks), Some(marks_dir), None) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let marks_lost = match marks_dir {
            "lost" => true,
            "kept" => false,
            _ => return Err(bad()),
        };
        let journal = match journal {
            "-" => None,
            hex => Some(u64::from_str_radix(hex, 16).map_err(|_| bad())?),
        };
        let below = below.parse().map_err(|_| bad())?;
        let marks = marks.split(',').filter(|mark| !mark.is_empty()).map(str::to_string).collect();
        Ok(Self { journal, below, marks, marks_lost })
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
struct Parsed {
    /// The journal's id; `None` when its header is missing or damaged.
    id: Option<u64>,
    /// The number the next entry takes.
    next: u64,
    entries: Vec<Entry>,
    /// Where the next entry goes: after the last whole one, or after the header.
    end: usize,
    /// The header is whole and from this boot.
    this_boot: bool,
    /// The header is missing or damaged, or bytes follow the last whole entry.
    torn: bool,
}

impl Parsed {
    fn parse(bytes: &[u8], boot: &[u8]) -> Self {
        let mut parsed = Self { id: None, next: 0, entries: vec![], end: 0, this_boot: false, torn: true };
        // Missing, empty or damaged, the header was lost with whatever followed it.
        let Some((id, next, written_in, mut at)) = parse_header(bytes) else { return parsed };
        parsed.id = Some(id);
        parsed.torn = false;
        parsed.next = next;
        parsed.this_boot = written_in == boot;
        while at < bytes.len() {
            let Some((entry, len)) = Entry::decode(&bytes[at..]) else {
                parsed.torn = true;
                break;
            };
            parsed.next = parsed.next.max(entry.number + 1);
            parsed.entries.push(entry);
            at += len;
        }
        parsed.end = at;
        parsed
    }

    /// Whether every entry appended is here to read: nothing torn, nothing from a boot whose writes may be gone.
    fn trusted(&self) -> bool {
        self.this_boot && !self.torn
    }

    fn dirty(&self) -> Dirty {
        match self.trusted() {
            false => Dirty::Unknown,
            true => self.entries.iter().fold(Dirty::nothing(), |all, entry| all.with(&entry.dirty)),
        }
    }
}

/// The magic, the journal's id, the number the next entry takes, the boot it was written in, and a CRC of them all.
fn header(id: u64, next: u64, boot: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(id.to_be_bytes());
    out.extend(next.to_be_bytes());
    out.push(boot.len() as u8);
    out.extend(boot);
    let crc = crc32fast::hash(&out);
    out.extend(crc.to_be_bytes());
    out
}

/// The header's id, next number and boot, and where the entries start.
fn parse_header(bytes: &[u8]) -> Option<(u64, u64, &[u8], usize)> {
    if bytes.get(..4)? != MAGIC {
        return None;
    }
    let id = u64::from_be_bytes(bytes.get(4..12)?.try_into().ok()?);
    let next = u64::from_be_bytes(bytes.get(12..20)?.try_into().ok()?);
    let boot_len = *bytes.get(20)? as usize;
    let boot = bytes.get(21..21 + boot_len)?;
    let end = 21 + boot_len;
    let crc = u32::from_be_bytes(bytes.get(end..end + 4)?.try_into().ok()?);
    (crc32fast::hash(&bytes[..end]) == crc).then_some((id, next, boot, end + 4))
}

/// A random number, from the keys the standard library draws from the system for its hash maps.
fn random_id() -> u64 {
    std::collections::hash_map::RandomState::new().hash_one(std::process::id())
}

/// The boot the machine is in, where the system names one; otherwise empty, and every boot looks the same.
#[cfg(target_vendor = "apple")]
fn boot_id() -> Vec<u8> {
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
fn boot_id() -> Vec<u8> {
    std::fs::read("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim_ascii().to_vec()
}

/// Windows names no boot, and its flush reaches the disk.
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn boot_id() -> Vec<u8> {
    vec![]
}

#[cfg(test)]
mod tests;
