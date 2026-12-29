//! Freeing what a prune set aside. A prune's walk does not unlink a saved file: it renames it into the area's
//! `freeing/`, outside every generation, under the hex of its identity key, after a flushed record of the content the
//! capture saved and the path it had. A later run frees it only while it holds a write lease on it, which the kernel
//! grants only while no other open file description has the file, a writable mapping whose descriptor was closed
//! included, and only when the bytes it reads under that lease are the saved ones. Bytes that moved are backed up, and
//! the backup recorded, before anything is unlinked. A file no record names is backed up and never freed.
//!
//! What a run frees on comes from `decide::locality`, read once as the run starts. On Linux it is the lease or
//! nothing. macOS gives no ordinary process leases, so there a file is freed only when a scan saw every process of
//! this user and none of them holds it, matched by its inode, and only when no other user may write it. On a volume
//! nothing proves, every entry is kept, and an entry whose stamp moved since it was set aside is named.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd};
use std::path::Path;

use super::area::{self, Area, FREEING, FREEING_LOG, FREEING_LOG_NEXT};
#[cfg(target_os = "macos")]
use super::holders::Scan;
use super::prune::left_by;
use super::sys::{self, Dir, Kind, Stat};
use super::{Copy, DiskBackend, points};
use crate::lanes::backend::{CaptureSet, FreedAside, SavedAside};
use crate::lanes::decide::locality::{Reach, locality};
use crate::lanes::decide::prune::{self, Aside, AsideFound, Free, Holding, Left};
use crate::lanes::history::{ContentId, File, FileKind, Trees};
use crate::lanes::ids::hex;
use crate::{Error, Result};

/// The prefix of the lease probe's scratch file in `freeing/`: never an entry's name, which is hex.
const PROBE: &str = ".new-lease-";

/// What the record says of one set-aside entry: what was saved of it, the path it had in its generation, and its
/// stamp as the walk set it aside.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    aside: Aside<ContentId>,
    path: String,
    stamp: Option<Stamp>,
}

/// A file's size and modification time as the walk saw them before it set the file aside, which the rename keeps: a
/// kept file whose stamp moved since was written after its generation retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    size: u64,
    mtime: i128,
}

impl Stamp {
    pub(super) fn of(stat: &Stat) -> Stamp {
        Stamp { size: stat.size, mtime: stat.mtime.nanos() }
    }

    fn parse(field: &str) -> Option<Stamp> {
        let (size, mtime) = field.strip_prefix('m')?.split_once('.')?;
        Some(Stamp { size: size.parse().ok()?, mtime: mtime.parse().ok()? })
    }
}

impl Record {
    /// One line: the entry's name, `s` and the saved content's hex, `c` for a cache directory or `b` for an entry no
    /// record named whose bytes were backed up, the path's hex, and `m` with the stamp's size and mtime, if known.
    fn line(&self, name: &str) -> String {
        let state = match self.aside {
            Aside::Saved(content) => format!("s{}", hex(&content.0)),
            Aside::Cache => "c".into(),
            Aside::BackedUp => "b".into(),
        };
        let stamp = self.stamp.map(|s| format!(" m{}.{}", s.size, s.mtime)).unwrap_or_default();
        format!("{name} {state} {}{stamp}\n", hex(self.path.as_bytes()))
    }

    fn parse(line: &str) -> Option<(String, Record)> {
        let mut fields = line.split(' ');
        let (name, state, path) = (fields.next()?, fields.next()?, fields.next()?);
        let stamp = match fields.next() {
            Some(field) => Some(Stamp::parse(field)?),
            None => None,
        };
        if fields.next().is_some() {
            return None;
        }
        let aside = match state.split_at_checked(1)? {
            ("s", content) => Aside::Saved(ContentId(area::unhex(content)?.try_into().ok()?)),
            ("c", "") => Aside::Cache,
            ("b", "") => Aside::BackedUp,
            _ => return None,
        };
        let path = String::from_utf8(area::unhex(path)?).ok()?;
        Some((name.to_string(), Record { aside, path, stamp }))
    }
}

/// The name a set-aside entry with this identity key has in `freeing/`.
pub(super) fn name_of(key: &[u8]) -> Result<CString> {
    sys::cstring(hex(key).as_bytes())
}

/// Records, flushed, what the capture saved of each file and which directories are cache through and through, before
/// the walk sets any of them aside: an entry in `freeing/` is never there without its record, unless something other
/// than loom put it there.
pub(super) fn record_set_aside(area: &Area, set: &CaptureSet) -> Result<()> {
    let mut lines = String::new();
    // A name already taken holds what an earlier walk set aside, maybe another file swapped in at its rename: its line
    // stays its own, and this walk's rename to that name fails and leaves the file for a later run.
    let taken = |key: &[u8]| -> Result<bool> {
        let name = name_of(key)?;
        Ok(area.freeing.stat_at(&name).map_err(Error::io("look in the set-aside area"))?.is_some())
    };
    for (key, path) in &set.paths {
        if taken(key)? {
            continue;
        }
        if let Some(content) = set.read.get(key) {
            lines.push_str(&Record { aside: Aside::Saved(*content), path: path.clone(), stamp: None }.line(&hex(key)));
        }
    }
    for (key, path) in &set.cache_dirs {
        lines.push_str(&Record { aside: Aside::Cache, path: path.clone(), stamp: None }.line(&hex(key)));
    }
    append(area, &lines, true)
}

/// Adds to the record the stamp of each file the walk set aside, unflushed: a stamp only lets a report name a late
/// write, so one a crash loses costs nothing more.
pub(super) fn record_stamps(area: &Area, stamps: &[(String, Stamp)]) -> Result<()> {
    if stamps.is_empty() {
        return Ok(());
    }
    let records = records(area)?;
    let lines: String = stamps
        .iter()
        .filter_map(|(name, stamp)| Some(Record { stamp: Some(*stamp), ..records.get(name)?.clone() }.line(name)))
        .collect();
    append(area, &lines, false)
}

/// Records that a backup holds each entry's bytes: from then on it is freed while its bytes are the backed-up ones, or,
/// when no record named it, kept and never backed up again.
pub(super) fn record_saved(area: &Area, saved: &[SavedAside], paths: &BTreeMap<String, String>) -> Result<()> {
    let mut lines = String::new();
    for SavedAside { name, content } in saved {
        let path = paths.get(name).cloned().unwrap_or_else(|| name.clone());
        let stamp = None;
        lines.push_str(&Record { aside: content.map_or(Aside::BackedUp, Aside::Saved), path, stamp }.line(name));
    }
    append(area, &lines, true)
}

/// Appends `lines` to the record, and when `flush`, flushes it, and the area too when this made the record. They
/// start on a line of their own, so a line an earlier append left torn never swallows the first of them.
fn append(area: &Area, lines: &str, flush: bool) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let io = |e| Error::io("write the set-aside record")(e);
    let made = area.dir.stat_at(FREEING_LOG).map_err(io)?.is_none();
    let mut file = area.dir.append_at(FREEING_LOG, 0o600).map_err(io)?;
    file.write_all(format!("\n{lines}").as_bytes()).map_err(io)?;
    if flush {
        file.sync_all().map_err(io)?;
        if made {
            area.dir.sync().map_err(io)?;
        }
    }
    Ok(())
}

/// The record, the last line for a name winning. A torn or foreign line is skipped, which only ever makes an entry
/// unknown: kept and backed up, never freed.
fn records(area: &Area) -> Result<BTreeMap<String, Record>> {
    let mut text = String::new();
    match area.dir.open_file_at(FREEING_LOG) {
        Ok(mut file) => file.read_to_string(&mut text).map_err(Error::io("read the set-aside record"))?,
        Err(e) if sys::is_missing(&e) => 0,
        Err(e) => return Err(Error::io("open the set-aside record")(e)),
    };
    Ok(text.lines().filter_map(Record::parse).collect())
}

/// Puts in place a record of only the entries still set aside.
fn rewrite(area: &Area, records: &BTreeMap<String, Record>) -> Result<()> {
    let io = |e| Error::io("rewrite the set-aside record")(e);
    // An unlink a power cut undid would bring back an entry no record names, which is then never freed.
    area.freeing.sync().map_err(io)?;
    let lines: String = records.iter().map(|(name, record)| record.line(name)).collect();
    let mut file = area.dir.truncate_at(FREEING_LOG_NEXT, 0o600).map_err(io)?;
    file.write_all(lines.as_bytes()).and_then(|()| file.sync_all()).map_err(io)?;
    points::at(points::PRUNE_RECORD_REWRITTEN);
    sys::rename_at(&area.dir, FREEING_LOG_NEXT, FREEING_LOG).map_err(io)?;
    area.dir.sync().map_err(io)
}

/// How a file is known to be unused: a lease the kernel granted, or on macOS a complete scan that saw no holder; or
/// nothing proves it.
enum Watch {
    Leases,
    #[cfg(target_os = "macos")]
    Scan {
        complete: bool,
        scan: Scan,
        root: std::path::PathBuf,
    },
    Unproven,
}

impl DiskBackend {
    /// Whether freeing in the copy's volume rests on write leases now. Where it does not, a set-aside file is freed
    /// only on macOS's scan, which never sees a program that embeds loom, or not at all.
    pub fn frees_by_lease(&mut self, place: &crate::lanes::lane::Binding) -> Result<bool> {
        let copy = self.copy(place)?;
        Ok(self.reach_of(&copy)? == Reach::Lease)
    }

    /// What freeing may rest on in the volume of the copy's set-aside area, read afresh, since an export may have
    /// begun since the last run. Leases are tried only where the volume could rest on them.
    pub(super) fn reach_of(&mut self, copy: &Copy) -> Result<Reach> {
        let at = copy.place.area.join(FREEING.to_string_lossy().as_ref());
        let mut facts = (self.settings.volume)(copy.area.freeing.as_fd(), &at)?;
        facts.leases = true;
        let reach = locality(&facts);
        if reach != Reach::Lease || self.leases_on(copy)? {
            return Ok(reach);
        }
        facts.leases = false;
        Ok(locality(&facts))
    }

    /// Whether the volume holding the copy's set-aside area grants write leases as freeing needs them, tried there
    /// once per volume.
    fn leases_on(&mut self, copy: &Copy) -> Result<bool> {
        let mount = copy.area.freeing.stat().map_err(Error::io("stat the set-aside area"))?.mount;
        if let Some(grants) = self.leases.get(&mount) {
            return Ok(*grants);
        }
        let grants = (self.settings.leases)(&copy.place.area.join(FREEING.to_string_lossy().as_ref()))?;
        self.leases.insert(mount, grants);
        Ok(grants)
    }

    /// Frees each set-aside entry by `prune::may_free`, on the proof `reach` names, and hands back for a backup the
    /// bytes it must save first. Where `reach` proves nothing, every entry is kept.
    pub(super) fn free_aside(
        &mut self,
        trees: &mut dyn Trees,
        place: &crate::lanes::lane::Binding,
        reach: &Reach,
    ) -> Result<FreedAside> {
        let copy = self.copy(place)?;
        let area = &copy.area;
        let mut names = area.freeing.names().map_err(Error::io("list the set-aside area"))?;
        names.retain(|name| !name.to_bytes().starts_with(PROBE.as_bytes()));
        let mut records = records(area)?;
        let mut freed = FreedAside::default();
        if area.freeing_made {
            freed.lost =
                records.keys().filter(|name| !names.iter().any(|n| n.to_string_lossy() == name.as_str())).count()
                    as u64;
        }
        if names.is_empty() {
            if !records.is_empty() {
                rewrite(area, &BTreeMap::new())?;
            }
            return Ok(freed);
        }
        let watch = match reach {
            Reach::Lease => Watch::Leases,
            #[cfg(target_os = "macos")]
            Reach::Scan => {
                let root = copy.place.area.join(FREEING.to_string_lossy().as_ref());
                let inodes = names
                    .iter()
                    .filter_map(|name| area.freeing.stat_at(name).ok().flatten())
                    .map(|stat| (stat.dev, stat.ino))
                    .collect();
                let scan = Scan::of_files(std::slice::from_ref(&root), &inodes);
                Watch::Scan { complete: scan.holders(&root).complete, scan, root }
            }
            _ => Watch::Unproven,
        };
        let mut backed_up: Vec<(String, Option<File>)> = vec![];
        let mut present = HashSet::new();
        for name in names {
            let text = name.to_string_lossy().into_owned();
            let record = records.get(&text).cloned();
            let outcome = match &watch {
                Watch::Unproven => kept_unproven(&area.freeing, &name),
                watch => free_one(&area.freeing, &name, record.as_ref(), watch),
            };
            match outcome {
                Ok(Freeing::Freed { broken }) => {
                    freed.freed += 1;
                    if broken {
                        freed.broken.push(record.map_or(text, |r| r.path));
                    }
                }
                Ok(Freeing::BackUp(file)) => {
                    let path = record.as_ref().map_or(text.clone(), |r| r.path.clone());
                    let taken = backed_up.iter().any(|(p, _)| *p == path);
                    let content = record.as_ref().map(|_| file.content_id());
                    freed.waiting += file.bytes.len() as u64;
                    backed_up.push((if taken { text.clone() } else { path }, Some(file)));
                    freed.saved.push(SavedAside { name: text.clone(), content });
                    freed.left.push((text.clone(), Left::NotSaved));
                    present.insert(text);
                }
                Ok(Freeing::Gone) => {}
                Ok(Freeing::Kept { why, size }) => {
                    freed.waiting += size;
                    if let Some(record) = record.filter(|r| written_since(&area.freeing, &name, r)) {
                        freed.written_after.push(record.path);
                    }
                    freed.left.push((text.clone(), why));
                    present.insert(text);
                }
                Err(e) => {
                    freed.left.push((text.clone(), left_by(&e)));
                    present.insert(text);
                }
            }
        }
        let before = records.len();
        records.retain(|name, _| present.contains(name));
        if records.len() != before {
            rewrite(area, &records)?;
        }
        if !backed_up.is_empty() {
            let empty = trees.empty_tree()?;
            freed.backup = Some(trees.edit(&empty, &backed_up)?);
        }
        Ok(freed)
    }

    pub(super) fn record_saved_aside(
        &mut self,
        place: &crate::lanes::lane::Binding,
        saved: &[SavedAside],
    ) -> Result<()> {
        let copy = self.copy(place)?;
        let paths = records(&copy.area)?.into_iter().map(|(name, record)| (name, record.path)).collect();
        record_saved(&copy.area, saved, &paths)
    }
}

/// What became of one set-aside entry.
enum Freeing {
    /// Unlinked or removed. `broken` when its lease broke before the unlink was done.
    Freed { broken: bool },
    /// Read while unused, holding bytes no record holds: the caller backs them up before anything is unlinked.
    BackUp(File),
    /// Kept, with its length for the space still waiting.
    Kept { why: Left, size: u64 },
    /// No longer there.
    Gone,
}

/// An entry in a volume nothing proves: kept, with its length for the space still waiting.
fn kept_unproven(freeing: &Dir, name: &CStr) -> io::Result<Freeing> {
    Ok(match freeing.stat_at(name)? {
        Some(stat) => Freeing::Kept { why: Left::Unproven, size: stat.size },
        None => Freeing::Gone,
    })
}

/// Whether a kept entry's stamp moved since the walk set it aside.
fn written_since(freeing: &Dir, name: &CStr, record: &Record) -> bool {
    let now = freeing.stat_at(name).ok().flatten().map(|stat| Stamp::of(&stat));
    record.stamp.is_some_and(|then| now.is_some_and(|now| now != then))
}

fn free_one(freeing: &Dir, name: &CStr, record: Option<&Record>, watch: &Watch) -> io::Result<Freeing> {
    let Some(stat) = freeing.stat_at(name)? else { return Ok(Freeing::Gone) };
    let recorded = record.map(|r| r.aside);
    match stat.kind {
        // A cache's directory holds nothing anyone saved: it goes whole, unread.
        Kind::Dir if recorded == Some(Aside::Cache) => {
            let mount = freeing.stat()?.mount;
            Ok(match remove_tree(freeing, name, mount)? {
                true => Freeing::Freed { broken: false },
                false => Freeing::Kept { why: Left::NotEmpty, size: 0 },
            })
        }
        Kind::File => {
            let recorded = recorded.filter(|aside| *aside != Aside::Cache);
            free_file(freeing, name, recorded, watch, stat.size)
        }
        _ => Ok(Freeing::Kept { why: Left::UnknownIdentity, size: stat.size }),
    }
}

/// A set-aside file: opened without following a link and without waiting on a lease another holds, leased or checked
/// against the scan, read, and freed only by `prune::may_free`.
fn free_file(
    freeing: &Dir,
    name: &CStr,
    recorded: Option<Aside<ContentId>>,
    watch: &Watch,
    size: u64,
) -> io::Result<Freeing> {
    let mut file = freeing.open_file_at(name)?;
    let holding = match watch {
        Watch::Leases if sys::take_write_lease(&file)? => Holding::Nobody,
        Watch::Leases => Holding::Someone,
        #[cfg(target_os = "macos")]
        Watch::Scan { complete: false, .. } => Holding::Unknown,
        #[cfg(target_os = "macos")]
        Watch::Scan { scan, root, .. } => {
            let stat = file.metadata()?;
            let inode = (std::os::unix::fs::MetadataExt::dev(&stat), std::os::unix::fs::MetadataExt::ino(&stat));
            match scan.holds(root, &name.to_string_lossy(), inode) || sys::others_may_write(&file)? {
                true => Holding::Someone,
                false => Holding::Nobody,
            }
        }
        Watch::Unproven => Holding::Unknown,
    };
    let content = match (recorded, holding) {
        (Some(Aside::Saved(_)), Holding::Someone | Holding::Unknown) | (Some(Aside::BackedUp), _) => None,
        _ => read_whole(&mut file).ok(),
    };
    let found = AsideFound { recorded, holding, content: content.as_ref().map(File::content_id) };
    match prune::may_free(&found) {
        Free::Free => {
            let text = name.to_string_lossy();
            let leased = matches!(watch, Watch::Leases);
            // A lease that broke since the read means something opened the file: it stays.
            if leased && !sys::holds_write_lease(&file)? {
                return Ok(Freeing::Kept { why: Left::InUse, size });
            }
            points::at_entry(points::PRUNE_LEASED, &text);
            match freeing.unlink_at(name) {
                Err(e) if !sys::is_missing(&e) => return Err(e),
                _ => {}
            }
            points::at_entry(points::PRUNE_FREED, &text);
            let broken = leased && !sys::holds_write_lease(&file)?;
            Ok(Freeing::Freed { broken })
        }
        Free::BackUp => match content {
            Some(file) => Ok(Freeing::BackUp(file)),
            None => Ok(Freeing::Kept { why: Left::Unreadable, size }),
        },
        Free::Keep(why) => Ok(Freeing::Kept { why, size }),
    }
}

fn read_whole(file: &mut std::fs::File) -> io::Result<File> {
    let mode = file.metadata()?.permissions();
    let mut bytes = vec![];
    file.read_to_end(&mut bytes)?;
    let executable = std::os::unix::fs::PermissionsExt::mode(&mode) & 0o111 != 0;
    Ok(File { kind: if executable { FileKind::Executable } else { FileKind::Normal }, bytes: bytes.into() })
}

/// Removes the directory `name` and everything under it on `mount`, never through a link. `false` when something
/// stays: an entry on another mount, or one that came back.
fn remove_tree(parent: &Dir, name: &CStr, mount: u64) -> io::Result<bool> {
    let dir = match parent.open_at(name) {
        Ok(dir) => dir,
        Err(e) if sys::is_missing(&e) => return Ok(true),
        Err(e) if sys::is_link_or_not_dir(&e) => return Ok(false),
        Err(e) => return Err(e),
    };
    if dir.stat()?.mount != mount {
        return Ok(false);
    }
    let mut whole = true;
    for child in dir.names()? {
        match dir.stat_at(&child)? {
            Some(stat) if stat.kind == Kind::Dir => whole &= remove_tree(&dir, &child, mount)?,
            Some(_) => match dir.unlink_at(&child) {
                Err(e) if !sys::is_missing(&e) => return Err(e),
                _ => {}
            },
            None => {}
        }
    }
    match parent.rmdir_at(name) {
        Ok(()) => Ok(whole),
        Err(e) if sys::is_missing(&e) => Ok(whole),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the volume holding the folder `at` grants write leases as freeing needs them, tried on a scratch file of
/// loom's own there: granted while only the taker has the file open, refused while another descriptor has it open for
/// writing, and refused while it is mapped shared and writable with its descriptor closed. On Linux also: an open by
/// another starts a break the holder sees, and the signal it sends ends nobody.
pub fn grants_leases(at: &Path) -> Result<bool> {
    let dir = Dir::open(at)?;
    let name = sys::cstring(format!("{PROBE}{}", area::random_hex()?).as_bytes())?;
    let io = |e| Error::io("try a write lease")(e);
    let created = dir.create_empty_at(&name, 0o600).map_err(io)?;
    let path = at.join(name.to_string_lossy().as_ref());
    let tried = try_leases(created, &path);
    let removed = dir.unlink_at(&name);
    let grants = tried.map_err(io)?;
    removed.map_err(io)?;
    Ok(grants)
}

/// Every lease that must be granted is asked for on `created`, the file's only open description, before anything
/// opens it again: a child another thread spawns meanwhile holds a copy of each descriptor until its exec, and a copy
/// of another description would read as a holder.
fn try_leases(created: std::fs::File, path: &Path) -> io::Result<bool> {
    match sys::take_write_lease(&created) {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(e) if unsupported(&e) => return Ok(false),
        Err(e) => return Err(e),
    }
    if !breaks_are_seen(&created, path)? {
        return Ok(false);
    }
    drop(created);
    // From here each lease must be refused, which a lingering copy cannot turn into a grant.
    let granted = || -> io::Result<bool> {
        let file = std::fs::File::open(path)?;
        sys::take_write_lease(&file)
    };
    let mut writer = std::fs::OpenOptions::new().write(true).open(path)?;
    writer.write_all(b"lease")?;
    let refused_to_a_writer = !granted()?;
    drop(writer);
    let mapping = Mapping::shared_writable(path)?;
    let refused_to_a_mapping = !granted()?;
    drop(mapping);
    Ok(refused_to_a_writer && refused_to_a_mapping)
}

/// Linux: an open for writing that will not wait meets the lease `held` holds, and fails without leaving the file
/// open, and the holder sees the break it started.
#[cfg(target_os = "linux")]
fn breaks_are_seen(held: &std::fs::File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    let opened = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path);
    let met = matches!(&opened, Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK));
    Ok(met && !sys::holds_write_lease(held)?)
}

/// macOS sends a break as a kqueue event, which a run that frees and lets go at once never waits on.
#[cfg(not(target_os = "linux"))]
fn breaks_are_seen(_: &std::fs::File, _: &Path) -> io::Result<bool> {
    Ok(true)
}

/// A lease the kernel will not give this process at all: macOS refuses `F_SETLEASE` with `EPERM` to an ordinary one.
fn unsupported(e: &io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|n| [libc::ENOTSUP, libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::EPERM].contains(&n))
}

/// A shared, writable mapping of a whole file, whose descriptor is closed once it is made.
struct Mapping {
    at: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    fn shared_writable(path: &Path) -> io::Result<Mapping> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len() as usize;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mapping { at, len })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.at, self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_line_reads_back_as_written_and_a_torn_one_reads_as_nothing() {
        let saved = Record { aside: Aside::Saved(ContentId([7; 32])), path: "d/a b\nc.txt".into(), stamp: None };
        let stamped = Record { stamp: Some(Stamp { size: 4, mtime: -1_500 }), ..saved.clone() };
        for record in [saved, stamped, Record { aside: Aside::Cache, path: "target".into(), stamp: None }] {
            let line = record.line("00ff");
            assert_eq!(Record::parse(line.trim_end()), Some(("00ff".to_string(), record.clone())));
            assert_eq!(Record::parse(&line[..line.len() / 2]), None, "{line:?} torn");
        }
        assert_eq!(Record::parse("00ff x 61"), None);
    }

    /// The signal a break sends is `SIGURG`, which no process acts on unless it asks to; `SIGIO`, the default, would
    /// end this test's process before its last line.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lease_break_signals_urgent_data_and_ends_nobody() {
        use std::os::unix::fs::OpenOptionsExt;
        const F_GETSIG: libc::c_int = 11;
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("f");
        std::fs::write(&path, b"f").unwrap();
        let held = std::fs::File::open(&path).unwrap();
        assert!(sys::take_write_lease(&held).unwrap());
        let opened = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&path);
        assert_eq!(opened.err().and_then(|e| e.raw_os_error()), Some(libc::EWOULDBLOCK), "the open met the lease");
        assert!(!sys::holds_write_lease(&held).unwrap(), "the holder sees the break");
        assert_eq!(unsafe { libc::fcntl(held.as_raw_fd(), F_GETSIG) }, libc::SIGURG);
    }

    /// A writer's description another process still holds, as a child spawned before the writer closed holds it
    /// until its exec, refuses a lease; a copy of the lease holder's own descriptor does not. So the probe makes its
    /// file with no writer and asks for every lease that must be granted before opening it again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lingering_writer_refuses_a_lease_and_the_probe_makes_its_file_with_none() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let created = dir.create_empty_at(c"f", 0o600).unwrap();
        let flags = unsafe { libc::fcntl(created.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY, "made with no writer");
        let copy = created.try_clone().unwrap();
        assert!(sys::take_write_lease(&created).unwrap(), "a copy of the holder's own descriptor is no holder");
        drop((created, copy));

        let lingering = std::fs::OpenOptions::new().write(true).open(scratch.path().join("f")).unwrap();
        let file = dir.open_file_at(c"f").unwrap();
        assert!(!sys::take_write_lease(&file).unwrap(), "a writer still open elsewhere");
        drop(lingering);
    }

    /// The proof freeing rests on in the temporary folder's volume, in the words a job's expectation uses: `lease`,
    /// `scan`, or `unproven:` and why.
    fn judged(dir: &Path) -> String {
        use crate::lanes::decide::locality::Why;
        let opened = Dir::open(dir).unwrap();
        let mut facts = super::super::locality::facts(std::os::fd::AsFd::as_fd(&opened), dir).unwrap();
        facts.leases = grants_leases(dir).unwrap();
        let why = match locality(&facts) {
            Reach::Lease => return "lease".into(),
            Reach::Scan => return "scan".into(),
            Reach::Unproven(unproven) => unproven.why,
        };
        let why = match why {
            Why::Fuse => "fuse",
            Why::Overlay => "overlay",
            Why::Network(_) => "network",
            Why::NotAllowListed(_) => "not-allow-listed",
            Why::NotLocal => "not-local",
            Why::NotADisk => "not-a-disk",
            Why::Exported(_) => "exported",
            Why::NoLeases => "no-leases",
        };
        format!("unproven:{why} ({})", facts.volume)
    }

    /// A job that puts the temporary folder on a volume names what freeing may rest on there; a local volume rests on
    /// a lease on Linux and on the scan on macOS.
    #[test]
    fn the_temporary_folder_s_volume_is_judged_as_the_job_expects() {
        let local = if cfg!(target_os = "linux") { "lease" } else { "scan" };
        let expected = std::env::var("LOOM_VCS_TEST_VOLUME").unwrap_or_else(|_| local.into());
        let scratch = tempfile::tempdir().unwrap();
        let judged = judged(scratch.path());
        assert_eq!(judged.split(' ').next(), Some(expected.as_str()), "{judged}");
    }

    /// A lease's reach is the kernel's: a writer in another pid namespace, or one the job holds outside the namespace
    /// this test runs in, refuses it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lease_is_refused_while_another_process_holds_the_file_for_writing() {
        let scratch = tempfile::tempdir().unwrap();
        let (path, holder) = match std::env::var_os("LOOM_VCS_TEST_HELD") {
            Some(held) => (std::path::PathBuf::from(held), None),
            None => {
                let path = scratch.path().join("held");
                std::fs::write(&path, b"held").unwrap();
                let mut holder = std::process::Command::new("/bin/sh")
                    .args(["-c", r#"exec 3>>"$1"; echo held; read line"#, "sh"])
                    .arg(&path)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut said = String::new();
                let out = holder.stdout.as_mut().unwrap();
                std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut said).unwrap();
                assert_eq!(said, "held\n");
                (path, Some(holder))
            }
        };
        let granted = sys::take_write_lease(&std::fs::File::open(&path).unwrap()).unwrap();
        if let Some(mut holder) = holder {
            drop(holder.stdin.take());
            holder.wait().unwrap();
        }
        assert!(!granted, "a lease was granted while {} was held for writing", path.display());
    }

    /// Linux grants a lease on the test volumes and refuses it to a writer and a writable mapping; macOS refuses
    /// every lease to an ordinary process, which the probe reads as a volume without leases.
    #[test]
    fn the_lease_probe_says_whether_freeing_can_rest_on_leases_and_removes_its_file() {
        let scratch = tempfile::tempdir().unwrap();
        assert_eq!(grants_leases(scratch.path()).unwrap(), cfg!(target_os = "linux"));
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0, "the probe removed its file");
    }
}
