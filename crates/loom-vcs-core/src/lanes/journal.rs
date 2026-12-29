//! The save journal of one copy: what hooks report written, kept until a save that read it is published.
//!
//! A hook appends the paths its tool call wrote before it saves, so a save that defers, or a process that dies, leaves
//! them for the next save. A save reads every open entry, captures those paths, and clears what it read only once what
//! it captured is published, or once it found nothing to publish. Every non-empty set is appended, even one already
//! open: a running save may have read that entry, and its clear drops it.
//!
//! The journal lives in a directory of its own, which the backend gives each copy: `journal`, whose header holds a
//! random id, the number the next entry takes and the boot it was written in, followed by numbered, CRC-checked
//! entries; and `journal.ok`, which holds the id of the journal it vouches for. Each step opens the directory, locks
//! it, and reaches both files through it (`dir`), so a directory replaced meanwhile only ever takes a step's writes
//! with it, where no reader looks.
//!
//! Trust is the only thing written down. The journal is read as the set of its entries only when `journal.ok` names
//! its id, and its header is whole and from this boot with nothing torn after it. Anything else reads as `Unknown`,
//! and the save walks the whole copy: a lost or torn file, a lost directory, a power cut, a hook that gave up. A loss
//! can therefore only take trust away, never add it.
//!
//! Only two steps write `journal.ok`, each together with a journal it wrote in the same call: a copy's creation, and
//! a save that reads an untrusted journal. That save resets before it walks: a new journal under a new id with one
//! `Unknown` entry, and a token for it. Whatever a hook wrote before the reset is found by the walk after it, and
//! only that save's clear drops the `Unknown`. A clear only removes: it drops the entries numbered below where its
//! save's read ended, from the journal its save read and only while that journal is still trusted.
//!
//! A hook appends under the lock only to a trusted journal. One that finds it untrusted removes `journal.ok` instead,
//! and every way a hook can fail ends with it removing `journal.ok` by path, which needs no lock: past its deadline
//! for the lock, the directory unreadable, a failed write. The journal read as `Unknown` already; the removal keeps it
//! so where a power cut could undo the loss that made it untrusted.
//!
//! Every system loom-vcs ships on names its boot by a random value that cannot outlive the boot: Linux and macOS
//! their own, Windows one kept in a volatile registry key. A power cut can then only leave a journal that reads as
//! `Unknown`, and a crash of the process leaves what it wrote in the page cache, so the journal flushes nothing. Where
//! no boot can be named, every write and removal is made durable. The token holds the journal's id, so a cut that
//! keeps one of a reset's two renames and loses the other leaves them unmatched.

mod dir;

use std::fmt;
use std::fs::File;
use std::hash::BuildHasher as _;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use self::dir::{Dir, Flush, sync_path};
use super::dirty::{Dirty, Touched};
use super::ids::GenId;
use crate::fault::kill_point;
use crate::{Error, Result};

/// The open entries of a journal, as one `Dirty`, and where the read ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenEntries {
    pub dirty: Dirty,
    pub through: Through,
    /// Why the journal could neither be read nor reset, so the save walks the whole copy and every save after it will,
    /// until it can; `None` when it could.
    pub unreadable: Option<String>,
}

/// Where a read of a journal ended: what a clear after it may drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Through {
    /// The journal read, by its id; `None` when the read could not reset it, so its clear drops nothing.
    pub(crate) journal: Option<u64>,
    /// The number the next entry takes: every entry the read saw is numbered below it.
    pub(crate) below: u64,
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
const JOURNAL_TMP: &str = ".journal.tmp";
const TOKEN: &str = "journal.ok";
const TOKEN_TMP: &str = ".journal.ok.tmp";
const PATHS: u8 = 0;
const UNKNOWN: u8 = 1;
/// The longest boot identifier a header holds.
const BOOT_MAX: usize = 64;

/// A journal in a directory of its own.
pub struct FileJournal {
    dir: PathBuf,
    boot: Vec<u8>,
    /// How long the lock is waited for: past it, `Error::Busy`, after an append has removed the token.
    until: Option<Instant>,
}

impl FileJournal {
    /// The journal in `dir`, read in the boot the machine is in.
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

    /// Makes `dir` and an empty, trusted journal in it, for a copy made there; only the copy's creation calls this.
    pub fn make(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(Error::io(dir.display()))?;
        Self::at(dir).made()
    }

    /// Makes an empty journal where this one is, as read in its boot, and its token, only where no journal is. A
    /// create run again, or finished by a recovery, so leaves a journal hooks already append to as it is, and never
    /// vouches for a journal it did not write: one left without its token stays `Unknown` until a save resets it.
    pub fn made(self) -> Result<Self> {
        self.locked(|dir| {
            if dir.open_file(JOURNAL)?.is_some() {
                return Ok(());
            }
            let id = random_id();
            self.write_journal(dir, id, 0, &[])?;
            self.write_token(dir, id)?;
            dir.sync(self.flush())
        })?
        .ok_or_else(|| Error::NotFound(format!("the journal's directory {}", self.dir.display())))?;
        Ok(self)
    }

    /// What a save reading now would read: `Unknown` unless the journal is trusted. It writes nothing and takes no
    /// lock, so it never waits on a hook that holds one; it is a look, never a read a clear may follow.
    pub fn peek(&self) -> Result<Dirty> {
        let dir = match Dir::open(&self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Dirty::Unknown),
            dir => dir.map_err(Error::io(self.dir.display()))?,
        };
        let read = self.read(&dir)?;
        Ok(if read.trusted() { read.parsed.dirty() } else { Dirty::Unknown })
    }

    /// Opens the directory and holds its lock while `f` runs; `None` without running `f` when the directory is gone.
    fn locked<T>(&self, f: impl FnOnce(&Dir) -> Result<T>) -> Result<Option<T>> {
        let dir = match Dir::open(&self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            dir => dir.map_err(Error::io(self.dir.display()))?,
        };
        dir.lock(self.until, || Error::Busy(format!("the save journal in {} stayed locked", self.dir.display())))?;
        kill_point("journal: locked");
        f(&dir).map(Some)
    }

    /// The journal and its token as they are now.
    fn read(&self, dir: &Dir) -> Result<Read> {
        let token = dir.read(TOKEN)?.and_then(|bytes| Some(u64::from_be_bytes(bytes.try_into().ok()?)));
        let mut file = dir.open_file(JOURNAL)?;
        let mut bytes = vec![];
        if let Some(file) = &mut file {
            file.read_to_end(&mut bytes).map_err(Error::io(dir.path(JOURNAL).display()))?;
        }
        Ok(Read { parsed: Parsed::parse(&bytes, &self.boot), token, file })
    }

    /// Writes the whole journal through a new file renamed in; durable once the directory is flushed.
    fn write_journal(&self, dir: &Dir, id: u64, next: u64, entries: &[Entry]) -> Result<()> {
        let mut bytes = header(id, next, &self.boot);
        for entry in entries {
            bytes.extend(entry.encode());
        }
        dir.replace(JOURNAL, JOURNAL_TMP, &bytes, self.flush())
    }

    fn write_token(&self, dir: &Dir, id: u64) -> Result<()> {
        dir.replace(TOKEN, TOKEN_TMP, &id.to_be_bytes(), self.flush())
    }

    /// Takes trust away from the journal by path, with no lock and no handle, so it works whatever kept the step from
    /// the directory. A token already gone, or its directory with it, is trust already taken; where nothing names the
    /// boot, that loss is flushed too, or the nearest directory above when the journal's own is gone.
    fn distrust(&self) -> Result<()> {
        let token = self.dir.join(TOKEN);
        match std::fs::remove_file(&token) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            removed => removed.map_err(Error::io(token.display()))?,
        }
        sync_path(&self.dir, self.flush())
    }

    /// Reads the journal, or, when it is not trusted, resets it before the save walks: a new journal under an id the
    /// read did not see, holding one `Unknown`, then its token.
    fn read_or_reset(&self, dir: &Dir) -> Result<OpenEntries> {
        let read = self.read(dir)?;
        if read.trusted() {
            let through = Through { journal: read.parsed.id, below: read.parsed.next };
            return Ok(OpenEntries { dirty: read.parsed.dirty(), through, unreadable: None });
        }
        let id = std::iter::repeat_with(random_id).find(|id| ![read.parsed.id, read.token].contains(&Some(*id)));
        let id = id.ok_or_else(|| Error::Bug("no fresh journal id".into()))?;
        self.write_journal(dir, id, 1, &[Entry { number: 0, dirty: Dirty::Unknown }])?;
        self.write_token(dir, id)?;
        dir.sync(self.flush())?;
        Ok(OpenEntries { dirty: Dirty::Unknown, through: Through { journal: Some(id), below: 1 }, unreadable: None })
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
}

impl Journal for FileJournal {
    fn append(&mut self, dirty: &Dirty) -> Result<()> {
        if dirty.is_nothing() {
            return Ok(());
        }
        let appended = self.locked(|dir| {
            let read = self.read(dir)?;
            // Untrusted, the journal already reads as `Unknown`, and only a save's reset trusts it again.
            let (true, Some(mut file)) = (read.trusted(), read.file) else {
                return dir.remove(TOKEN).and_then(|()| dir.sync(self.flush()));
            };
            let path = dir.path(JOURNAL);
            file.seek(SeekFrom::Start(read.parsed.end as u64)).map_err(Error::io(path.display()))?;
            let entry = Entry { number: read.parsed.next, dirty: dirty.clone() };
            file.write_all(&entry.encode()).map_err(Error::io(path.display()))?;
            dir.sync_file(&file, JOURNAL, self.flush())?;
            // The names this append went through may be a reset's that was never flushed, its save killed first; a
            // power cut could then bring back an older journal and its token, both trusted, without this entry.
            dir.sync(self.flush())
        });
        match appended {
            Ok(Some(())) => Ok(()),
            // A directory that is gone reads as `Unknown` already.
            Ok(None) => self.distrust(),
            Err(e) => self.distrust().and(Err(e)),
        }
    }

    /// A journal that cannot be read or reset reads as `Unknown` with nothing to clear, so the save walks; only a lock
    /// held past the deadline is an error, which defers the save. A directory that is gone is made again.
    fn open(&mut self) -> Result<OpenEntries> {
        let read = match self.locked(|dir| self.read_or_reset(dir)) {
            Ok(None) => std::fs::create_dir_all(&self.dir)
                .map_err(Error::io(self.dir.display()))
                .and_then(|()| self.locked(|dir| self.read_or_reset(dir))),
            read => read,
        };
        let unreadable = match read {
            Ok(Some(open)) => return Ok(open),
            Err(Error::Busy(why)) => return Err(Error::Busy(why)),
            Ok(None) => format!("the save journal's directory {} is gone again", self.dir.display()),
            Err(e) => e.to_string(),
        };
        let through = Through { journal: None, below: 0 };
        Ok(OpenEntries { dirty: Dirty::Unknown, through, unreadable: Some(unreadable) })
    }

    fn clear_through(&mut self, through: &Through) -> Result<()> {
        let Some(id) = through.journal else { return Ok(()) };
        self.locked(|dir| {
            let read = self.read(dir)?;
            if !read.trusted() || read.parsed.id != Some(id) {
                return Ok(());
            }
            let count = read.parsed.entries.len();
            let kept: Vec<Entry> =
                read.parsed.entries.into_iter().filter(|entry| entry.number >= through.below).collect();
            if kept.len() == count {
                return Ok(());
            }
            self.write_journal(dir, id, read.parsed.next, &kept)?;
            dir.sync(self.flush())
        })
        .map(drop)
    }
}

/// The journal and its token, as one step read them.
struct Read {
    parsed: Parsed,
    /// The id `journal.ok` vouches for; `None` when it is gone, or holds anything but an id.
    token: Option<u64>,
    /// The journal, open where the next entry is appended; `None` when there is none.
    file: Option<File>,
}

impl Read {
    /// Whether every entry appended is here to read: the token vouches for this journal, and its header is whole and
    /// from this boot with nothing torn after it.
    fn trusted(&self) -> bool {
        self.parsed.whole() && self.token.is_some() && self.token == self.parsed.id
    }
}

impl fmt::Display for Through {
    /// The journal's id in hex, or `-`, and the number below which the read saw every entry.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.journal {
            Some(id) => write!(f, "{id:016x}:{}", self.below),
            None => write!(f, "-:{}", self.below),
        }
    }
}

impl FromStr for Through {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let bad = || Error::Refused(format!("{text:?} is not where a journal read ended"));
        let (journal, below) = text.split_once(':').ok_or_else(bad)?;
        let journal = match journal {
            "-" => None,
            hex => Some(u64::from_str_radix(hex, 16).map_err(|_| bad())?),
        };
        Ok(Self { journal, below: below.parse().map_err(|_| bad())? })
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

    /// Whether the header is whole and from this boot, with nothing torn after it.
    fn whole(&self) -> bool {
        self.this_boot && !self.torn
    }

    fn dirty(&self) -> Dirty {
        match self.whole() {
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

/// Windows keeps the boot's name in a volatile registry key, which it holds in memory only: the name cannot outlive
/// the boot. A logoff unloads the key with the user's registry too, which costs one walk.
#[cfg(windows)]
fn boot_id() -> Vec<u8> {
    windows_boot::name().map(String::into_bytes).unwrap_or_default()
}

#[cfg(windows)]
mod windows_boot {
    use std::sync::OnceLock;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{ERROR_CHILD_MUST_BE_VOLATILE, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_CREATED_NEW_KEY, REG_OPTION_NON_VOLATILE,
        REG_OPTION_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegGetValueW,
        RegSetValueExW,
    };

    /// The key, under the user's registry, and its value holding the name.
    const KEY: &str = r"Software\loom-vcs-boot";
    const VALUE: &str = "id";
    /// The child a check of the key's volatility tries to make.
    const PROBE: &str = "probe";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// An open registry key, closed when dropped.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `RegCreateKeyExW` and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// Opens `name` under `parent`, making it with `options` where none is, and whether this call made it.
    fn create(parent: HKEY, name: &str, options: u32) -> Result<(Key, bool), u32> {
        let name = wide(name);
        let (mut key, mut disposition) = (std::ptr::null_mut(), 0);
        // SAFETY: the name is NUL-terminated, and both out-pointers are valid for the call.
        let done = unsafe {
            RegCreateKeyExW(
                parent,
                name.as_ptr(),
                0,
                std::ptr::null(),
                options,
                KEY_READ | KEY_WRITE,
                std::ptr::null(),
                &mut key,
                &mut disposition,
            )
        };
        match done {
            ERROR_SUCCESS => Ok((Key(key), disposition == REG_CREATED_NEW_KEY)),
            error => Err(error),
        }
    }

    /// Whether the key lives in memory only: Windows refuses such a key a child kept on disk.
    fn volatile(key: &Key) -> bool {
        match create(key.0, PROBE, REG_OPTION_NON_VOLATILE) {
            Err(error) => error == ERROR_CHILD_MUST_BE_VOLATILE,
            Ok((probe, _)) => {
                drop(probe);
                let probe = wide(PROBE);
                // SAFETY: the name is NUL-terminated.
                unsafe { RegDeleteKeyW(key.0, probe.as_ptr()) };
                false
            }
        }
    }

    fn set(key: &Key, name: &str) -> bool {
        let (value, data) = (wide(VALUE), wide(name));
        let len = u32::try_from(data.len() * 2).unwrap_or(u32::MAX);
        // SAFETY: the value name is NUL-terminated, and `data` holds the `len` bytes passed.
        unsafe { RegSetValueExW(key.0, value.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), len) == ERROR_SUCCESS }
    }

    fn get(key: &Key) -> Option<String> {
        let value = wide(VALUE);
        let mut data = [0u16; 64];
        let mut len = u32::try_from(size_of_val(&data)).unwrap_or(u32::MAX);
        // SAFETY: the value name is NUL-terminated, and `data` holds the `len` bytes the call writes at most.
        let done = unsafe {
            RegGetValueW(
                key.0,
                std::ptr::null(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut len,
            )
        };
        let chars = (len as usize / 2).saturating_sub(1);
        let name = (done == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&data[..chars.min(data.len())]))?;
        (name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(name)
    }

    /// How often a read that finds no name is made, and the pause between: the process that made the key writes the
    /// name within microseconds of making it.
    const READS: u32 = 8;
    const PAUSE: Duration = Duration::from_millis(1);

    /// The boot's name as this process read it. Only a name is kept: a process that kept "no name" would run unnamed
    /// beside named ones, so their journals would never agree and every save would walk while it lives.
    pub(super) struct Remembered(OnceLock<String>);

    impl Remembered {
        pub(super) const fn new() -> Self {
            Self(OnceLock::new())
        }

        /// The name remembered, or the one `read` finds within a few tries.
        pub(super) fn get_or_read(&self, mut read: impl FnMut() -> Option<String>) -> Option<String> {
            if let Some(name) = self.0.get() {
                return Some(name.clone());
            }
            let name = (0..READS).find_map(|tried| {
                if tried > 0 {
                    std::thread::sleep(PAUSE);
                }
                read()
            })?;
            Some(self.0.get_or_init(|| name).clone())
        }
    }

    /// The boot's name: 128 random bits, written by the first process to make the key in this boot and read by every
    /// other. `None` when the key cannot be made or read, or is kept on disk; the journal then names no boot and is not
    /// trusted across the change.
    pub(super) fn name() -> Option<String> {
        static NAME: Remembered = Remembered::new();
        NAME.get_or_read(read)
    }

    fn read() -> Option<String> {
        let (key, made) = create(HKEY_CURRENT_USER, KEY, REG_OPTION_VOLATILE).ok()?;
        if made {
            let name = format!("{:016x}{:016x}", super::random_id(), super::random_id());
            return set(&key, &name).then_some(name);
        }
        if volatile(&key) { get(&key) } else { None }
    }
}

/// Elsewhere no boot is named, and every write is made durable.
#[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
fn boot_id() -> Vec<u8> {
    vec![]
}

#[cfg(test)]
mod tests;
