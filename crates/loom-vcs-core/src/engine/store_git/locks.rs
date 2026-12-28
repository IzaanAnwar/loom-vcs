//! The store's locks between processes.
//!
//! Every lock file is opened without truncating, locked and never removed: the kernel releases a lock when its holder
//! dies, so on a file system that honours it a held lock always has a live holder, and nothing is ever removed to
//! break one. Each time the store lock is taken, the probe refuses a file system where that does not hold.
//!
//! - `open`: every process holds it shared while it has the store open, with a record of itself in `open.d/` that it
//!   holds locked; `gc` takes it exclusive, so it runs only when nobody has the store open, and can name who has.
//! - `lock`: the store lock, held by the one writer that publishes. The holder writes who it is into the file, whole
//!   and checked, so a waiter can say what it waits for.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

const OPEN_FILE: &str = "open";
const OPEN_DIR: &str = "open.d";
const STORE_LOCK: &str = "lock";

/// How long a person's command waits to open the store while `gc` holds it alone; told the store is busy, they run it
/// again once `gc` ends. A hook's save waits its own budget instead (`Repo::open_within`).
pub(crate) const OPEN_WAIT: Duration = Duration::from_secs(2);

fn lock_file(path: &Path) -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    options.open(path).map_err(Error::io(path.display()))
}

/// Whether `file` was free and is now locked.
fn try_lock(file: &File, exclusive: bool, path: &Path) -> Result<bool> {
    match os::lock(file, exclusive, false) {
        Ok(()) => Ok(true),
        Err(e) if os::would_block(&e) => Ok(false),
        Err(e) => Err(Error::io(path.display())(e)),
    }
}

/// Locks `file`, waiting while another holds it.
fn wait_lock(file: &File, exclusive: bool, path: &Path) -> Result<()> {
    os::lock(file, exclusive, true).map_err(Error::io(path.display()))
}

/// Takes the lock on `file` by `until`, or returns `busy()`: tries again with a pause that doubles up to 100 ms. With
/// no `until`, waits as long as it takes.
pub(crate) fn lock_until(
    file: &File,
    exclusive: bool,
    path: &Path,
    until: Option<Instant>,
    busy: impl Fn() -> Error,
) -> Result<()> {
    let Some(until) = until else { return wait_lock(file, exclusive, path) };
    let mut pause = Duration::from_millis(5);
    while !try_lock(file, exclusive, path)? {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(busy());
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(100));
    }
    Ok(())
}

/// `flock`: whole-file, and never in the way of a read, so anyone may read a holder's record.
#[cfg(not(windows))]
mod os {
    use std::fs::File;

    pub(super) fn lock(file: &File, exclusive: bool, wait: bool) -> std::io::Result<()> {
        let taken = match (exclusive, wait) {
            (true, true) => return file.lock(),
            (false, true) => return file.lock_shared(),
            (true, false) => file.try_lock(),
            (false, false) => file.try_lock_shared(),
        };
        taken.map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => std::io::ErrorKind::WouldBlock.into(),
            std::fs::TryLockError::Error(e) => e,
        })
    }

    pub(super) fn would_block(e: &std::io::Error) -> bool {
        e.kind() == std::io::ErrorKind::WouldBlock
    }
}

/// `LockFileEx` locks bytes, and refuses every other handle a read of the bytes it locks, so the lock covers one byte
/// far past any record: the record stays readable to everyone, as with `flock`.
#[cfg(windows)]
mod os {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    /// The locked byte's offset: past any record, and below the top of the range so it never overflows.
    const LOCKED_AT: u64 = 1 << 62;

    pub(super) fn lock(file: &File, exclusive: bool, wait: bool) -> std::io::Result<()> {
        let mut flags = 0;
        if exclusive {
            flags |= LOCKFILE_EXCLUSIVE_LOCK;
        }
        if !wait {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let mut at = OVERLAPPED::default();
        at.Anonymous.Anonymous.Offset = LOCKED_AT as u32;
        at.Anonymous.Anonymous.OffsetHigh = (LOCKED_AT >> 32) as u32;
        // SAFETY: the handle is the open file's, and `at` lives through the call, which is synchronous on a file not
        // opened for overlapped I/O. The lock goes when the handle closes.
        match unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut at) } {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub(super) fn would_block(e: &std::io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
    }
}

/// Who holds a lock, as its record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub host: String,
    pub pid: u32,
    /// The program's name and its subcommand.
    pub command: String,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "process {} on {} ({})", self.pid, self.host, self.command)
    }
}

/// A record is one fixed size, so a new one always overwrites all of the last in place, and a read that races the
/// write fails its check instead of naming a holder nobody is.
const RECORD_LEN: usize = 256;
const FIELD_LEN: usize = 120;
const RECORD_MAGIC: &[u8; 4] = b"lvh1";

impl Holder {
    fn this_process() -> Self {
        Self { host: host_name(), pid: std::process::id(), command: command_of(std::env::args()) }
    }

    fn encode(&self) -> [u8; RECORD_LEN] {
        let mut out = [0u8; RECORD_LEN];
        out[..4].copy_from_slice(RECORD_MAGIC);
        out[4..8].copy_from_slice(&self.pid.to_be_bytes());
        for (at, field) in [(8, &self.host), (8 + FIELD_LEN, &self.command)] {
            let cut = field.floor_char_boundary(FIELD_LEN);
            out[at..at + cut].copy_from_slice(&field.as_bytes()[..cut]);
        }
        let crc = crc32fast::hash(&out[..RECORD_LEN - 4]);
        out[RECORD_LEN - 4..].copy_from_slice(&crc.to_be_bytes());
        out
    }

    /// The holder a record names; `None` for no record or a torn one.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; RECORD_LEN] = bytes.try_into().ok()?;
        let (body, crc) = bytes.split_last_chunk::<4>()?;
        if !body.starts_with(RECORD_MAGIC) || crc32fast::hash(body) != u32::from_be_bytes(*crc) {
            return None;
        }
        let text = |at: usize| {
            let field = &body[at..at + FIELD_LEN];
            String::from_utf8_lossy(&field[..field.iter().position(|b| *b == 0).unwrap_or(FIELD_LEN)]).into_owned()
        };
        let pid = u32::from_be_bytes(body[4..8].try_into().ok()?);
        Some(Self { host: text(8), pid, command: text(8 + FIELD_LEN) })
    }

    /// Who holds the store lock at `root`, by its record, read without locking: `None` when there is none, or when the
    /// read met a write.
    pub fn of_store(root: &Path) -> Option<Self> {
        holder(&root.join(STORE_LOCK))
    }

    /// Writes this holder's record over whatever the file held.
    fn write_into(&self, file: &File, path: &Path) -> Result<()> {
        write_at_start(file, &self.encode()).map_err(Error::io(path.display()))
    }
}

#[cfg(unix)]
fn write_at_start(file: &File, bytes: &[u8]) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, 0)
}

#[cfg(windows)]
fn write_at_start(file: &File, bytes: &[u8]) -> std::io::Result<()> {
    let mut done = 0;
    while done < bytes.len() {
        done += std::os::windows::fs::FileExt::seek_write(file, &bytes[done..], done as u64)?;
    }
    Ok(())
}

/// What a process runs, for its holder record: the program's name and its subcommand, a plain word. Anyone with the
/// store can read the record, and any other argument may be a path or a URL with credentials in it.
fn command_of(mut args: impl Iterator<Item = String>) -> String {
    let program = args.next().map(|path| {
        let name = Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned());
        name.unwrap_or_default()
    });
    let plain = |word: &String| {
        word.chars().next().is_some_and(|first| first.is_ascii_alphanumeric())
            && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    let subcommand = args.next().filter(plain);
    program.into_iter().chain(subcommand).collect::<Vec<_>>().join(" ")
}

/// Who holds the lock at `path`, by its record, read without locking.
fn holder(path: &Path) -> Option<Holder> {
    Holder::decode(&std::fs::read(path).ok()?)
}

fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length; the name ends at its first nul.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            return String::from_utf8_lossy(&buf[..end]).into_owned();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// The store open in this process: `open` held shared, with a record in `open.d/`; or held alone, by `gc`.
#[derive(Debug)]
pub(crate) struct OpenHold {
    _open: File,
    record: Option<(PathBuf, File)>,
}

impl OpenHold {
    /// Holds the store open, waiting up to `wait` while `gc` holds it alone, then refusing as busy.
    pub(crate) fn shared(root: &Path, wait: Duration) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = root.join(OPEN_FILE);
        let open = lock_file(&path)?;
        lock_until(&open, false, &path, Some(Instant::now() + wait), || {
            Error::Busy("git's collection holds the store alone; run this again once it ends".into())
        })?;
        let dir = root.join(OPEN_DIR);
        std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
        let record = dir.join(format!("{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let file = lock_file(&record)?;
        wait_lock(&file, true, &record)?;
        Holder::this_process().write_into(&file, &record)?;
        Ok(Self { _open: open, record: Some((record, file)) })
    }

    /// Holds the store alone, or refuses as busy, naming every process that has it open.
    pub(crate) fn alone(root: &Path) -> Result<Self> {
        let path = root.join(OPEN_FILE);
        let open = lock_file(&path)?;
        if try_lock(&open, true, &path)? {
            return Ok(Self { _open: open, record: None });
        }
        let (holders, unnamed) = open_holders(&root.join(OPEN_DIR))?;
        let mut named: Vec<String> = holders.iter().map(ToString::to_string).collect();
        if unnamed > 0 {
            named.push(format!("{unnamed} more"));
        }
        Err(Error::Busy(format!(
            "the store is open in {}",
            if named.is_empty() { "a process".into() } else { named.join(", ") }
        )))
    }
}

impl Drop for OpenHold {
    fn drop(&mut self) {
        if let Some((path, _file)) = self.record.take() {
            // Removed while still locked, so `gc` never takes it for a record left by a process that died.
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The holders whose records in `dir` are locked, and how many more hold one that cannot be opened: on Windows, a
/// record its owner is deleting on the way out. A record nobody holds was left by a process that died, and goes.
fn open_holders(dir: &Path) -> Result<(Vec<Holder>, usize)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok((vec![], 0)) };
    let (mut holders, mut unnamed) = (vec![], 0);
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file) = lock_file(&path) else {
            unnamed += 1;
            continue;
        };
        if try_lock(&file, true, &path)? {
            let _ = std::fs::remove_file(&path);
        } else if let Some(holder) = holder(&path) {
            holders.push(holder);
        } else {
            unnamed += 1;
        }
    }
    Ok((holders, unnamed))
}

/// The store lock, held by the one writer that publishes.
#[derive(Debug)]
pub(crate) struct StoreLock {
    _file: File,
}

impl StoreLock {
    /// Takes the store lock, telling `waiting` who holds it when it has to wait, then probes the file system. Past
    /// `until`, returns `busy` naming the holder; with no `until`, waits as long as it takes.
    pub(crate) fn take(root: &Path, waiting: &dyn Fn(Option<&Holder>), until: Option<Instant>) -> Result<Self> {
        let path = root.join(STORE_LOCK);
        let file = lock_file(&path)?;
        if !try_lock(&file, true, &path)? {
            let held_by = holder(&path);
            waiting(held_by.as_ref());
            lock_until(&file, true, &path, until, || {
                let who = held_by.as_ref().map_or("another process".to_string(), ToString::to_string);
                Error::Busy(format!("{who} holds the store lock"))
            })?;
        }
        probe(root, &path)?;
        Holder::this_process().write_into(&file, &path)?;
        Ok(Self { _file: file })
    }
}

/// Refuses a store on a file system where a lock may not hold: a network one, or one whose second open of the held
/// lock can take it too.
fn probe(root: &Path, held: &Path) -> Result<()> {
    let second = lock_file(held)?;
    verdict(root, remote_kind(root)?, try_lock(&second, true, held)?)
}

/// The probe's answer, from the file system's kind when it is a remote one, and whether a second open of the held
/// lock could take it.
fn verdict(root: &Path, remote: Option<String>, second_took_it: bool) -> Result<()> {
    if let Some(kind) = remote {
        return Err(Error::StoreFs(format!("{} is on {kind}, where a lock may not hold", root.display())));
    }
    if second_took_it {
        return Err(Error::StoreFs(format!("{} is on a file system that does not keep locks", root.display())));
    }
    Ok(())
}

/// The kind of file system `root` is on, when it is one a lock may not hold on.
#[cfg(target_vendor = "apple")]
fn remote_kind(root: &Path) -> Result<Option<String>> {
    let name =
        std::ffi::CString::new(root.as_os_str().as_encoded_bytes()).map_err(|e| Error::StoreFs(e.to_string()))?;
    // SAFETY: an all-zero statfs is a valid value to be filled in.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is nul-terminated and `stat` is valid to write.
    if unsafe { libc::statfs(name.as_ptr(), &mut stat) } != 0 {
        return Err(Error::io(root.display())(std::io::Error::last_os_error()));
    }
    // SAFETY: the kernel fills the name with a nul-terminated string.
    let kind = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) }.to_string_lossy().into_owned();
    Ok(fs_kind_refused(&kind).then_some(kind))
}

#[cfg(target_os = "linux")]
fn remote_kind(root: &Path) -> Result<Option<String>> {
    const REFUSED: [(i64, &str); 10] = [
        (0x6969, "nfs"),
        (0x517B, "smb"),
        (0xFE53_4D42, "smb2"),
        (0xFF53_4D42, "cifs"),
        (0x6573_5546, "fuse"),
        (0x0102_1997, "9p"),
        (0x00C3_6400, "ceph"),
        (0x5346_414F, "afs"),
        (0x7375_7245, "coda"),
        (0x564C, "ncp"),
    ];
    let name =
        std::ffi::CString::new(root.as_os_str().as_encoded_bytes()).map_err(|e| Error::StoreFs(e.to_string()))?;
    // SAFETY: an all-zero statfs is a valid value to be filled in.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is nul-terminated and `stat` is valid to write.
    if unsafe { libc::statfs(name.as_ptr(), &mut stat) } != 0 {
        return Err(Error::io(root.display())(std::io::Error::last_os_error()));
    }
    #[allow(clippy::unnecessary_cast)]
    let magic = stat.f_type as i64;
    Ok(REFUSED.iter().find(|(m, _)| *m == magic).map(|(_, kind)| (*kind).to_string()))
}

/// Other systems are checked by the lock alone.
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn remote_kind(_root: &Path) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(target_vendor = "apple")]
fn fs_kind_refused(kind: &str) -> bool {
    ["nfs", "smbfs", "afpfs", "webdav", "cifs", "ftp"].contains(&kind) || kind.contains("fuse")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While `gc` holds the store alone, opening it waits its bound and then refuses as busy, never longer: a hook's
    /// save has a second or two. Once `gc` lets go, it opens.
    #[test]
    fn opening_a_store_held_alone_waits_its_bound_then_refuses_as_busy() {
        let dir = tempfile::tempdir().unwrap();
        let alone = OpenHold::alone(dir.path()).unwrap();
        let started = Instant::now();
        let err = OpenHold::shared(dir.path(), Duration::from_millis(200)).unwrap_err();
        let waited = started.elapsed();
        assert!(matches!(err, Error::Busy(_)), "{err}");
        assert!(waited >= Duration::from_millis(200) && waited < Duration::from_secs(2), "{waited:?}");
        drop(alone);
        OpenHold::shared(dir.path(), Duration::ZERO).unwrap();
    }

    /// Anyone with the store can read a holder record, so it names the program and its subcommand and nothing else:
    /// an argument can be a URL with credentials in it, or a path.
    #[test]
    fn a_holder_record_names_the_program_and_its_subcommand_only() {
        let command = |args: &[&str]| command_of(args.iter().map(|arg| arg.to_string()));
        assert_eq!(command(&["/opt/tools/loom-vcs", "push", "https://me:token@host/repo"]), "loom-vcs push");
        assert_eq!(command(&["loom-vcs", "https://me:token@host/repo"]), "loom-vcs");
        assert_eq!(command(&["loom-vcs", "--token=secret", "push"]), "loom-vcs");
        assert_eq!(command(&[]), "");
    }

    /// A record that cannot be opened, as on Windows while its owner deletes it on the way out, is a holder whose name
    /// is unknown: the store is busy, never an I/O error.
    #[test]
    fn a_record_that_cannot_be_opened_counts_as_a_holder_without_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let open = OpenHold::shared(dir.path(), Duration::ZERO).unwrap();
        std::fs::create_dir_all(dir.path().join(OPEN_DIR).join("unopenable")).unwrap();
        let err = OpenHold::alone(dir.path()).unwrap_err();
        assert!(matches!(&err, Error::Busy(why) if why.contains("1 more")), "{err}");
        drop(open);
    }

    #[test]
    fn a_holder_record_reads_back_and_a_torn_or_damaged_one_names_nobody() {
        let holder = Holder { host: "h".repeat(300), pid: 42, command: "loom-vcs save ✓".into() };
        let bytes = holder.encode();
        let read = Holder::decode(&bytes).unwrap();
        assert_eq!((read.pid, read.command.as_str(), read.host.len()), (42, "loom-vcs save ✓", FIELD_LEN));
        let other = Holder { host: "x".into(), pid: 7, command: "y".into() }.encode();
        for cut in [8, 100, RECORD_LEN - 1] {
            let torn: Vec<u8> = other[..cut].iter().chain(&bytes[cut..]).copied().collect();
            assert_eq!(Holder::decode(&torn), None, "part of one record, the rest of another, at {cut}");
        }
        for cut in [0, 4, 100, RECORD_LEN - 1] {
            assert_eq!(Holder::decode(&bytes[..cut]), None, "cut short at {cut}");
        }
    }

    #[test]
    fn the_probe_refuses_a_remote_file_system_and_one_where_a_second_open_takes_a_held_lock() {
        let root = Path::new("/s");
        assert!(matches!(verdict(root, Some("nfs".into()), false), Err(Error::StoreFs(_))));
        assert!(matches!(verdict(root, None, true), Err(Error::StoreFs(_))));
        verdict(root, None, false).unwrap();
        #[cfg(target_vendor = "apple")]
        {
            assert!(fs_kind_refused("smbfs") && fs_kind_refused("macfuse"));
            assert!(!fs_kind_refused("apfs") && !fs_kind_refused("hfs"));
        }
    }

    #[test]
    fn a_held_lock_is_never_taken_by_a_second_open_here() {
        let dir = tempfile::tempdir().unwrap();
        let held = StoreLock::take(dir.path(), &|_| panic!("nobody else holds it"), None).unwrap();
        probe(dir.path(), &dir.path().join(STORE_LOCK)).unwrap();
        drop(held);
        assert!(dir.path().join(STORE_LOCK).is_file(), "a lock file is never removed");
    }
}
