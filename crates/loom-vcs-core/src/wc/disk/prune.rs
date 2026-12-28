//! Pruning a retired generation: moved from its slot into the prune area under a fresh name, read through the
//! descriptor that names it, and then only what that read saved, unchanged since, removed bottom up.
//!
//! A file joins what may be removed only by the identity of the descriptor its bytes were read through, and is removed
//! only while its ctime is the one recorded then. There is no unlink by descriptor, so the last check and the unlink are
//! two calls: a file another process of the same user puts at that name in between is the one residue, stated in the
//! command's help. Loom never changes a mode or a flag to force a removal.

use std::ffi::{CStr, CString};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use super::area;
use super::binding::Entry;
use super::holders::holders_of;
use super::identity::Identity;
use super::ignores::{Caches, NoIgnores};
use super::sys::{self, Dir, Kind, Stat, Time};
use super::walk::{Class, Rules, Tracked, join, walk_all};
use super::{Copy, DiskBackend, points};
use crate::lanes::backend::{Bytes, Capture, CaptureSet, Holders, Measure, Moved, PruneCapture, RootRemoval, Size};
use crate::lanes::decide::prune::{self, Captured, Held, Left, Location, Met};
use crate::lanes::history::{File, FileKind, Trees};
use crate::lanes::ids::TreeId;
use crate::lanes::lane::{Binding, Gen, Retired};
use crate::{Error, Result};

/// A generation's root as a prune run located it: open, so each step acts on that same directory wherever it is, and
/// the name it had in the prune area, so a step can tell that another process moved it out since.
pub(super) struct Located {
    identity: Identity,
    name: CString,
    root: Dir,
}

impl DiskBackend {
    pub(super) fn locate_retired(&mut self, place: &Binding, retired: &Retired) -> Result<(Location, String)> {
        let copy = self.copy(place)?;
        let identity = super::binding::identity_of(&retired.generation.binding)?;
        let Some(at) = copy.area.path_of(&identity, Some(retired.slot))? else {
            copy.area.forget(retired.generation.id)?;
            return Ok((Location::Nowhere, String::new()));
        };
        if at.starts_with("slots/") {
            return Ok((Location::Slot, at));
        }
        let (_, name) = copy.area.at(&at)?;
        self.hold(&copy, identity, name)?;
        let empty = self.located.as_ref().and_then(|located| located.root.names().ok()).is_some_and(|n| n.is_empty());
        Ok((Location::Prune { empty }, at))
    }

    /// Holds the root at `name` in the prune area, while it is the generation.
    fn hold(&mut self, copy: &Copy, identity: Identity, name: CString) -> Result<()> {
        self.located = None;
        if Identity::of(copy.area.id, &copy.area.prune, &name)? != Some(identity) {
            return Ok(());
        }
        let root = match copy.area.prune.open_at(&name) {
            Ok(root) => root,
            Err(e) if sys::is_missing(&e) || sys::is_link_or_not_dir(&e) => return Ok(()),
            Err(e) => return Err(Error::io(format!("open prune/{}", name.to_string_lossy()))(e)),
        };
        if root.stat().map_err(Error::io("stat a generation's root"))?.ino == identity.ino {
            self.located = Some(Located { identity, name, root });
        }
        Ok(())
    }

    /// The root this run located. A run resumed by a backend that did not locate it finds it in the prune area by
    /// identity.
    fn located(&mut self, copy: &Copy, identity: Identity) -> Result<Option<&Located>> {
        if self.located.as_ref().is_none_or(|located| located.identity != identity) {
            self.located = None;
            if let Some(at) = copy.area.path_of(&identity, None)?
                && let Some(name) = at.strip_prefix("prune/")
            {
                self.hold(copy, identity, sys::cstring(name.as_bytes())?)?;
            }
        }
        Ok(self.located.as_ref())
    }

    /// Whether the root this run located is still the generation's root at the name it had in the prune area.
    pub(super) fn root_still_in_place(&mut self, place: &Binding, generation: &Gen) -> Result<bool> {
        let copy = self.copy(place)?;
        let identity = super::binding::identity_of(&generation.binding)?;
        Ok(match self.located(&copy, identity)? {
            Some(located) => Identity::of(copy.area.id, &copy.area.prune, &located.name)? == Some(identity),
            None => false,
        })
    }

    /// The generation's root: the one this run located, wherever it is now, or else the one its identity leads to.
    fn root_of(&self, generation: &Binding) -> Result<Option<Dir>> {
        let identity = super::binding::identity_of(generation)?;
        match self.located.as_ref().filter(|located| located.identity == identity) {
            Some(located) => Ok(Some(located.root.try_clone().map_err(Error::io("hold a generation's root"))?)),
            None => Ok(self.open_generation(generation)?.map(|(_, root)| root)),
        }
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
        let moved = Identity::of(copy.area.id, &copy.area.prune, &fresh)?;
        if moved == Some(identity) {
            self.hold(&copy, identity, fresh)?;
            return Ok(Moved::Moved);
        }
        let at = format!("prune/{}", fresh.to_string_lossy());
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

    pub(super) fn generation_holders(&mut self, generation: &Gen) -> Result<Holders> {
        let identity = super::binding::identity_of(&generation.binding)?;
        // The run's own hold on the root is no process using it, so it is let go for the scan and taken again after.
        let held = self.located.take_if(|located| located.identity == identity).map(|located| located.name);
        let copy = self.copy_of(&identity)?;
        let holders = match copy.path_of(&identity)? {
            Some(path) => holders_of(path),
            None => Holders { seen: vec![], complete: true },
        };
        if let Some(name) = held {
            self.hold(&copy, identity, name)?;
        }
        Ok(holders)
    }

    /// Reads the generation through the descriptor that names it. Each regular file is opened once, read whole, and
    /// joins the set only as `prune::admit` judges the read; its bytes go into the change, or into the backup when it
    /// is ignored, from that same read. A declared cache's entries are listed and never read.
    pub(super) fn capture_retired(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        let Some(root) = self.root_of(&generation.binding)? else {
            return Ok(PruneCapture { tree: since.clone(), ignored: None, set: CaptureSet::default() });
        };
        let tracked = Tracked::of(trees, since)?;
        let rules = Rules { ignores: self.settings.ignores.clone(), caches: &self.settings.caches, tracked: &tracked };
        let now = (self.settings.now)();
        let mut set = CaptureSet::default();
        let mut edits: Vec<(String, Option<File>)> = vec![];
        let mut backed_up: Vec<(String, Option<File>)> = vec![];
        let mut seen = std::collections::HashSet::new();
        let listing = walk_all(&root, &rules, &mut |dir, name, listed| {
            let in_cache = listed.class == Class::Cache;
            let to_change = matches!(listed.class, Class::Tracked | Class::Untracked);
            if to_change {
                seen.insert(listed.path.clone());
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
                return Ok(());
            };
            let key = key(listed.stat.ino, birth);
            let captured = match listed.stat.kind {
                Kind::File if !in_cache => {
                    let (captured, file) = read_admitted(dir, name, &listed.path, &listed.stat, now);
                    if let (Captured::Saved { .. }, Some(file)) = (captured, file) {
                        set.read.insert(key.clone(), file.content_id());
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
        let ignored = match backed_up.is_empty() {
            true => None,
            false => {
                let empty = trees.empty_tree()?;
                Some(trees.edit(&empty, &backed_up)?)
            }
        };
        Ok(PruneCapture { tree: trees.edit(since, &edits)?, ignored, set })
    }

    pub(super) fn remove_saved(
        &mut self,
        trees: &dyn Trees,
        generation: &Gen,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>> {
        let Some(root) = self.root_of(&generation.binding)? else { return Ok(vec![]) };
        sys::raise_descriptor_limit();
        let mount = root.stat().map_err(Error::io("stat a generation's root"))?.mount;
        let mut walk = Removal { mount, trees, committed, left: vec![] };
        walk.under(&root, "")?;
        Ok(walk.left)
    }

    pub(super) fn remove_retired_root(&mut self, place: &Binding, generation: &Gen) -> Result<RootRemoval> {
        let copy = self.copy(place)?;
        points::at(points::PRUNE_FIND_ROOT);
        if !self.root_still_in_place(place, generation)? {
            return Ok(RootRemoval::MovedOut);
        }
        let Some(Located { name, .. }) = self.located.take() else { return Ok(RootRemoval::MovedOut) };
        points::at(points::PRUNE_RMDIR_ROOT);
        match copy.area.prune.rmdir_at(&name) {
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

/// One delete walk: the generation's mount, and the committed capture whose set and trees decide what goes.
struct Removal<'a> {
    mount: u64,
    trees: &'a dyn Trees,
    committed: &'a PruneCapture,
    left: Vec<(String, Left)>,
}

impl Removal<'_> {
    /// Removes, bottom up, what the set saved and has not changed since, and of files only those whose content the
    /// committed trees hold, never through a link or into another mount.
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
            let removed = if directory {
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

/// Why a removal left an entry, from the error it met.
fn left_by(e: &io::Error) -> Left {
    match e.raw_os_error() {
        Some(libc::ENOTEMPTY | libc::EEXIST) => Left::NotEmpty,
        Some(errno @ (libc::EACCES | libc::EPERM)) => Left::Denied { errno },
        Some(libc::EBUSY) => Left::Busy,
        Some(libc::EMFILE | libc::ENFILE) => Left::DescriptorLimit,
        _ => Left::Unreadable,
    }
}
