//! Pruning a retired generation: moved from its slot into the prune area under a fresh name, read through the
//! descriptor that names it, and then only what that read saved, unchanged since, cleared bottom up: a saved file is
//! set aside for a later run to free (`freeing`), and a link, a cache's file and an emptied directory are removed.
//!
//! A file joins what may be cleared only by the identity of the descriptor its bytes were read through, and is cleared
//! only while its ctime is the one recorded then. There is no rename by descriptor, so the last check and the rename
//! are two calls: a file another process of the same user puts at that name in between is set aside in its place, and
//! the later run backs up its bytes, which no record holds. Loom never changes a mode or a flag to force a removal.

use std::ffi::{CStr, CString};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use super::area;
use super::binding::Entry;
use super::freeing;
use super::holders::holders_of;
use super::identity::Identity;
use super::ignores::{Caches, NoIgnores};
use super::sys::{self, Dir, Kind, Stat, Time};
use super::walk::{Class, Rules, Tracked, join, walk_all};
use super::{Copy, DiskBackend, points};
use crate::lanes::backend::{
    Bytes, Capture, CaptureSet, Holders, Located, Measure, Moved, PruneCapture, PruneRoot, RootRemoval, Size,
};
use crate::lanes::decide::locality::Reach;
use crate::lanes::decide::prune::{self, Captured, Held, Left, Location, Met};
use crate::lanes::history::{File, FileKind, Trees};
use crate::lanes::ids::TreeId;
use crate::lanes::lane::{Binding, Gen, Retired};
use crate::{Error, Result};

/// A generation's root as a prune run located it in the prune area: open, so each step acts on that same directory
/// wherever it is now, and the name it had there, so a step can tell that another process moved it out since.
pub(super) struct HeldRoot {
    identity: Identity,
    name: CString,
    root: Dir,
}

/// The root at `name` in the prune area, opened while it is the generation.
fn hold(copy: &Copy, identity: Identity, name: CString) -> Result<Option<HeldRoot>> {
    if Identity::of(copy.area.id, &copy.area.prune, &name)? != Some(identity) {
        return Ok(None);
    }
    let root = match copy.area.prune.open_at(&name) {
        Ok(root) => root,
        Err(e) if sys::is_missing(&e) || sys::is_link_or_not_dir(&e) => return Ok(None),
        Err(e) => return Err(Error::io(format!("open prune/{}", name.to_string_lossy()))(e)),
    };
    let opened = root.stat().map_err(Error::io("stat a generation's root"))?.ino;
    Ok((opened == identity.ino).then_some(HeldRoot { identity, name, root }))
}

impl DiskBackend {
    /// Looks in the generation's slot, then in the prune area, never anywhere else.
    pub(super) fn locate_retired(&mut self, place: &Binding, retired: &Retired) -> Result<Located> {
        let copy = self.copy(place)?;
        let identity = super::binding::identity_of(&retired.generation.binding)?;
        let Some(at) = copy.area.path_of(&identity, Some(retired.slot))? else {
            copy.area.forget(retired.generation.id)?;
            return Ok(Located { location: Location::Nowhere, at: String::new(), root: None });
        };
        if at.starts_with("slots/") {
            return Ok(Located { location: Location::Slot, at, root: None });
        }
        let (_, name) = copy.area.at(&at)?;
        let held = hold(&copy, identity, name)?;
        let empty = held.as_ref().is_some_and(|held| held.root.names().is_ok_and(|names| names.is_empty()));
        Ok(Located { location: Location::Prune { empty }, at, root: held.map(PruneRoot::new) })
    }

    /// Whether the root is still the generation's root at the name it had in the prune area.
    pub(super) fn root_still_in_place(&mut self, place: &Binding, held: &HeldRoot) -> Result<bool> {
        let copy = self.copy(place)?;
        Ok(Identity::of(copy.area.id, &copy.area.prune, &held.name)? == Some(held.identity))
    }

    pub(super) fn move_retired(&mut self, place: &Binding, retired: &Retired) -> Result<Moved> {
        let copy = self.copy(place)?;
        if !copy.area.prune_area_is_safe()? {
            return Ok(Moved::PruneAreaUnsafe);
        }
        let identity = super::binding::identity_of(&retired.generation.binding)?;
        let (slots, slot) = copy.slot(retired.slot);
        let fresh = sys::cstring(area::random_hex()?.as_bytes())?;
        match slots.rename_no_replace(&slot, &copy.area.prune, &fresh) {
            Ok(()) => {}
            Err(e) if sys::is_missing(&e) => return Ok(Moved::Gone),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV | libc::EINVAL | libc::ENOTSUP)) => {
                return Ok(Moved::Unsupported);
            }
            Err(e) => match e.raw_os_error() {
                Some(errno @ (libc::EACCES | libc::EPERM | libc::EBUSY)) => return Ok(Moved::Denied { errno }),
                _ => return Err(Error::io(format!("move slot {}", retired.slot))(e)),
            },
        }
        points::at(points::PRUNE_MOVED);
        let at = format!("prune/{}", fresh.to_string_lossy());
        let moved = Identity::of(copy.area.id, &copy.area.prune, &fresh)?;
        if moved == Some(identity) {
            return Ok(match hold(&copy, identity, fresh)? {
                Some(held) => Moved::Moved { root: PruneRoot::new(held), at },
                None => Moved::Gone,
            });
        }
        let found = match moved {
            Some(found) => Entry::Foreign { identity: found, at: at.clone() }.binding(),
            None => return Ok(Moved::Gone),
        };
        match copy.area.prune.rename_no_replace(&fresh, slots, &slot) {
            Ok(()) => Ok(Moved::Mismatch { found, at: None }),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(Moved::Mismatch { found, at: Some(at) }),
            Err(e) => Err(Error::io(format!("put slot {} back", retired.slot))(e)),
        }
    }

    pub(super) fn fence_area(&mut self, place: &Binding) -> Result<()> {
        let copy = self.copy(place)?;
        let io = |e| Error::io("flush the slots and the prune area")(e);
        copy.area.slots.sync().map_err(io)?;
        copy.area.prune.sync().map_err(io)?;
        sys::fence(&copy.area.prune).map_err(io)
    }

    /// The processes seen holding the generation. Where freeing rests on leases, a process the scan could not inspect
    /// does not keep it: no file the walk sets aside is freed while anyone else holds it open or mapped.
    pub(super) fn generation_holders(&mut self, generation: &Gen, reach: &Reach) -> Result<Holders> {
        let identity = super::binding::identity_of(&generation.binding)?;
        let copy = self.copy_of(&identity)?;
        let mut holders = match copy.path_of(&identity)? {
            Some(path) => holders_of(path),
            None => Holders { seen: vec![], complete: true, hidden: None, refused: vec![] },
        };
        holders.complete |= *reach == Reach::Lease;
        points::at(points::PRUNE_SCANNED);
        Ok(holders)
    }

    /// Reads the generation through the root the run holds. Each regular file is opened once, read whole, and
    /// joins the set only as `prune::admit` judges the read; its bytes go into the change, or into the backup when it
    /// is ignored, from that same read. A declared cache's entries are listed and never read.
    pub(super) fn capture_retired(
        &mut self,
        trees: &mut dyn Trees,
        held: &HeldRoot,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        let root = &held.root;
        let tracked = Tracked::of(trees, since)?;
        let rules = Rules { ignores: self.settings.ignores.clone(), caches: &self.settings.caches, tracked: &tracked };
        let now = (self.settings.now)();
        let mut set = CaptureSet::default();
        let mut edits: Vec<(String, Option<File>)> = vec![];
        let mut backed_up: Vec<(String, Option<File>)> = vec![];
        let mut seen = std::collections::HashSet::new();
        let (mut cache_dirs, mut not_cache) = (std::collections::BTreeMap::new(), vec![]);
        let listing = walk_all(root, &rules, &mut |dir, name, listed| {
            let in_cache = listed.class == Class::Cache;
            let to_change = matches!(listed.class, Class::Tracked | Class::Untracked);
            if to_change {
                seen.insert(listed.path.clone());
            }
            if !in_cache {
                not_cache.push(listed.path.clone());
            }
            // The change takes only what differs from the last capture; a backup takes every ignored file.
            let mut save = |file: File| -> Result<()> {
                if !to_change {
                    backed_up.push((listed.path.clone(), Some(file)));
                } else if trees.file(since, &listed.path)?.as_ref() != Some(&file) {
                    edits.push((listed.path.clone(), Some(file)));
                }
                Ok(())
            };
            let Some(birth) = dir.birth_at(name).ok().flatten() else {
                set.left.push((listed.path.clone(), Left::Unreadable));
                not_cache.push(listed.path.clone());
                return Ok(());
            };
            let key = key(listed.stat.ino, birth);
            if in_cache && listed.stat.kind == Kind::Dir {
                cache_dirs.insert(listed.path.clone(), key.clone());
            }
            let captured = match listed.stat.kind {
                Kind::File if !in_cache => {
                    let (captured, file) = read_admitted(dir, name, &listed.path, &listed.stat, now);
                    if let (Captured::Saved { .. }, Some(file)) = (captured, file) {
                        set.read.insert(key.clone(), file.content_id());
                        set.paths.insert(key.clone(), listed.path.clone());
                        save(file)?;
                    }
                    captured
                }
                Kind::Symlink if !in_cache => match dir.read_link_at(name) {
                    Ok(target) => {
                        let file = File { kind: FileKind::Symlink, bytes: target.into() };
                        set.read.insert(key.clone(), file.content_id());
                        save(file)?;
                        Captured::Saved { ctime: listed.stat.ctime.nanos() }
                    }
                    Err(_) => Captured::Left(Left::Unreadable),
                },
                _ => {
                    if in_cache && listed.stat.kind != Kind::Dir {
                        set.caches.insert(key.clone());
                    }
                    Captured::Saved { ctime: listed.stat.ctime.nanos() }
                }
            };
            if let Captured::Left(why) = captured {
                set.left.push((listed.path.clone(), why));
            }
            set.entries.insert(key, captured);
            Ok(())
        })?;
        if mode == Capture::Whole {
            for path in tracked.files.keys() {
                if !seen.contains(path) && !listing.is_unknown(path) {
                    edits.push((path.clone(), None));
                }
            }
        }
        // A cache directory is set aside whole only when nothing under it is anything but cache.
        for path in not_cache.iter().chain(tracked.files.keys()) {
            for (end, _) in path.rmatch_indices('/') {
                cache_dirs.remove(&path[..end]);
            }
        }
        set.cache_dirs = cache_dirs.into_iter().map(|(path, key)| (key, path)).collect();
        let ignored = match backed_up.is_empty() {
            true => None,
            false => {
                let empty = trees.empty_tree()?;
                Some(trees.edit(&empty, &backed_up)?)
            }
        };
        Ok(PruneCapture { tree: trees.edit(since, &edits)?, ignored, set })
    }

    /// Records what the capture saved, then walks through the root the run holds: a move of the root during the walk
    /// leaves cleared what was cleared by then, all of it saved and recorded first.
    pub(super) fn set_aside_saved(
        &mut self,
        trees: &dyn Trees,
        held: &HeldRoot,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>> {
        sys::raise_descriptor_limit();
        let copy = self.copy_of(&held.identity)?;
        freeing::record_set_aside(&copy.area, &committed.set)?;
        points::at(points::PRUNE_ASIDE_RECORDED);
        let mount = held.root.stat().map_err(Error::io("stat a generation's root"))?.mount;
        let mut walk = Removal { mount, trees, committed, freeing: &copy.area.freeing, left: vec![], stamps: vec![] };
        let walked = walk.under(&held.root, "");
        freeing::record_stamps(&copy.area, &walk.stamps)?;
        walked?;
        Ok(walk.left)
    }

    pub(super) fn remove_retired_root(
        &mut self,
        place: &Binding,
        held: &HeldRoot,
        generation: &Gen,
    ) -> Result<RootRemoval> {
        let copy = self.copy(place)?;
        points::at(points::PRUNE_FIND_ROOT);
        if !self.root_still_in_place(place, held)? {
            return Ok(RootRemoval::MovedOut);
        }
        let name = &held.name;
        points::at(points::PRUNE_RMDIR_ROOT);
        match copy.area.prune.rmdir_at(name) {
            Ok(()) => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {
                return Ok(RootRemoval::NotEmpty);
            }
            Err(e) if sys::is_missing(&e) => return Ok(RootRemoval::MovedOut),
            Err(e) => return Err(Error::io(format!("remove prune/{}", name.to_string_lossy()))(e)),
        }
        points::at(points::PRUNE_ROOT);
        let io = |e| Error::io("flush the prune area")(e);
        copy.area.prune.sync().map_err(io)?;
        sys::fence(&copy.area.prune).map_err(io)?;
        copy.area.forget(generation.id)?;
        Ok(RootRemoval::Removed)
    }

    /// Every block the generation holds, shared with clones or not, and how many of its files have other names.
    pub(super) fn generation_size(&mut self, generation: &Gen) -> Result<Size> {
        let empty = Size { bytes: Bytes { n: 0, how: Measure::Allocated }, shared_names: 0 };
        let Some((_, root)) = self.open_generation(&generation.binding)? else { return Ok(empty) };
        let (tracked, caches) = (Tracked::default(), Caches::default());
        let rules = Rules { ignores: Arc::new(NoIgnores), caches: &caches, tracked: &tracked };
        let mut size = empty;
        walk_all(&root, &rules, &mut |_, _, listed| {
            size.bytes.n += listed.stat.blocks * 512;
            if listed.stat.kind != Kind::Dir && listed.stat.nlink > 1 {
                size.shared_names += 1;
            }
            Ok(())
        })?;
        Ok(size)
    }
}

/// How far from the read's start a file's stamps must be for the prune to tell a write from the read. The start comes
/// from the machine's clock and the stamps from the volume's, which a network or external volume can drift from.
pub const PRUNE_GRANULE: i128 = 1_000_000_000;

/// An entry's key in a capture set: its inode number and birth time, which name one file for its whole life.
fn key(ino: u64, birth: Time) -> Box<[u8]> {
    let mut key = ino.to_be_bytes().to_vec();
    key.extend(birth.sec.to_be_bytes());
    key.extend(birth.nsec.to_be_bytes());
    key.into()
}

/// One regular file's read, as `prune::admit` judges it: the stat the walk listed, the descriptor's stat after opening
/// and after reading it whole, and when the read started.
fn read_admitted(dir: &Dir, name: &CStr, path: &str, listed: &Stat, now: i128) -> (Captured, Option<File>) {
    let attempt = || -> io::Result<(Captured, Option<File>)> {
        let mut file = dir.open_file_at(name)?;
        let opened = file.metadata()?;
        let mut bytes = Vec::with_capacity(opened.len() as usize);
        file.read_to_end(&mut bytes)?;
        points::at_entry(points::PRUNE_READ, path);
        let after = file.metadata()?;
        let stat = |m: &std::fs::Metadata| prune::Stat {
            identity: m.ino(),
            size: m.size(),
            mtime: Time { sec: m.mtime(), nsec: m.mtime_nsec() }.nanos(),
            ctime: Time { sec: m.ctime(), nsec: m.ctime_nsec() }.nanos(),
        };
        let before = prune::Stat {
            identity: listed.ino,
            size: listed.size,
            mtime: listed.mtime.nanos(),
            ctime: listed.ctime.nanos(),
        };
        let read =
            prune::Read { before, opened: stat(&opened), after: stat(&after), started: now, granule: PRUNE_GRANULE };
        let captured = prune::admit(&read);
        let kind = if after.mode() & 0o111 != 0 { FileKind::Executable } else { FileKind::Normal };
        Ok((captured, Some(File { kind, bytes: bytes.into() })))
    };
    attempt().unwrap_or((Captured::Left(Left::Unreadable), None))
}

/// One clearing walk: the generation's mount, the committed capture whose set and trees decide what goes, and where
/// saved files are set aside.
struct Removal<'a> {
    mount: u64,
    trees: &'a dyn Trees,
    committed: &'a PruneCapture,
    freeing: &'a Dir,
    left: Vec<(String, Left)>,
    /// Each file set aside, by its name in `freeing/`, with its stamp as the walk checked it.
    stamps: Vec<(String, freeing::Stamp)>,
}

impl Removal<'_> {
    /// Clears, bottom up, what the set saved and has not changed since, and of files only those whose content the
    /// committed trees hold, never through a link or into another mount. A directory of nothing but cache is set
    /// aside whole, unwalked.
    fn under(&mut self, dir: &Dir, rel: &str) -> Result<()> {
        let names = match dir.names() {
            Ok(names) => names,
            Err(e) => {
                self.left.push((rel.to_string(), left_by(&e)));
                return Ok(());
            }
        };
        for name in names {
            let path = join(rel, &name);
            let stat = match dir.stat_at(&name) {
                Ok(Some(stat)) => stat,
                Ok(None) => continue,
                Err(e) => {
                    self.left.push((path, left_by(&e)));
                    continue;
                }
            };
            let key = match dir.birth_at(&name) {
                Ok(Some(birth)) => Some(key(stat.ino, birth)),
                Ok(None) => None,
                Err(e) if sys::is_missing(&e) => continue,
                Err(e) => {
                    self.left.push((path, left_by(&e)));
                    continue;
                }
            };
            let captured = key.as_ref().and_then(|key| self.committed.set.entries.get(key).copied());
            let held = match &key {
                Some(key) => self.committed.held(self.trees, key, &path)?,
                None => Held::Nowhere,
            };
            let directory = stat.kind == Kind::Dir;
            let met = Met { directory, same_mount: stat.mount == self.mount, ctime: stat.ctime.nanos() };
            if let Err(why) = prune::may_remove(met, captured, held) {
                self.left.push((path, why));
                continue;
            }
            let whole_cache = key.as_ref().filter(|key| directory && self.committed.set.cache_dirs.contains_key(*key));
            let removed = if let Some(key) = whole_cache {
                points::at_entry(points::PRUNE_SET_ASIDE, &path);
                dir.rename_no_replace(&name, self.freeing, &freeing::name_of(key)?)
            } else if directory {
                let child = match dir.open_at(&name) {
                    Ok(child) => child,
                    Err(e) if sys::is_missing(&e) => continue,
                    Err(e) => {
                        self.left.push((path, left_by(&e)));
                        continue;
                    }
                };
                if child.stat().map_err(Error::io(&path))?.ino != stat.ino {
                    self.left.push((path, Left::SwappedBeforeOpen));
                    continue;
                }
                let before = self.left.len();
                self.under(&child, &path)?;
                if self.left.len() > before {
                    continue;
                }
                points::at_entry(points::PRUNE_RMDIR, &path);
                dir.rmdir_at(&name)
            } else if let Some(key) = key.as_ref().filter(|_| stat.kind == Kind::File && held == Held::Saved) {
                points::at_entry(points::PRUNE_SET_ASIDE, &path);
                let aside = freeing::name_of(key)?;
                let set = self.set_aside(dir, &name, &aside, stat.ino);
                if set.is_ok() {
                    self.stamps.push((aside.to_string_lossy().into_owned(), freeing::Stamp::of(&stat)));
                }
                set
            } else {
                points::at_entry(points::PRUNE_UNLINK, &path);
                dir.unlink_at(&name)
            };
            match removed {
                Ok(()) => {}
                Err(e) if sys::is_missing(&e) => {}
                Err(e) => self.left.push((path, left_by(&e))),
            }
        }
        Ok(())
    }
}

impl Removal<'_> {
    /// Renames a saved file into `freeing/` under its identity's name. A file already there by that name is this same
    /// file under another of its names, so this name only goes.
    fn set_aside(&self, dir: &Dir, name: &CStr, aside: &CStr, ino: u64) -> io::Result<()> {
        match dir.rename_no_replace(name, self.freeing, aside) {
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => match self.freeing.stat_at(aside)? {
                Some(there) if there.ino == ino => dir.unlink_at(name),
                _ => Err(e),
            },
            renamed => renamed,
        }
    }
}

/// Why a removal left an entry, from the error it met. An open that would wait on another's lease meets a file in use.
pub(super) fn left_by(e: &io::Error) -> Left {
    match e.raw_os_error() {
        Some(libc::EWOULDBLOCK) => Left::InUse,
        Some(libc::ENOTEMPTY | libc::EEXIST) => Left::NotEmpty,
        Some(errno @ (libc::EACCES | libc::EPERM)) => Left::Denied { errno },
        Some(libc::EBUSY) => Left::Busy,
        Some(libc::EMFILE | libc::ENFILE) => Left::DescriptorLimit,
        _ => Left::Unreadable,
    }
}
