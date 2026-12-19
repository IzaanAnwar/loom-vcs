//! Building a generation privately in its slot. The number is logged before the slot exists and the identity after;
//! the target tree is written, the previous generation's untracked and ignored files carried, and every file and
//! directory flushed before the build is returned. Nothing here is ever at the copy's name.
//!
//! The build also writes the generation's stat record: loom wrote every tracked file from known content, and nothing
//! else writes the slot before the exchange, so a record stamped after the last write vouches for the target tree
//! without reading it back. Carried files are not in it: the first save reads them.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};

use super::binding::Entry;
use super::identity::Identity;
use super::ignores::Caches;
use super::stats::{Record, Seen};
use super::sys::{self, Dir, Kind, Stat};
use super::walk::{Class, Listed, Rules, Tracked, walk};
use super::{Copy, DiskBackend, area, points};
use crate::lanes::history::{File, FileKind, Trees};
use crate::lanes::ids::{GenId, TreeId};
use crate::lanes::lane::{Binding, Gen};
use crate::wc::clone::{self, At};
use crate::{Error, Result};

/// The mode of a directory a build makes.
const DIR_MODE: libc::mode_t = 0o755;

impl DiskBackend {
    pub(super) fn build_generation(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>> {
        let copy = self.copy(place)?;
        let Some((root, identity)) = make_slot(&copy, generation)? else { return Ok(None) };
        let empty = trees.empty_tree()?;
        let mut writer = Writer::new(&root);
        for (path, file) in trees.diff(&empty, target)? {
            if let Some(file) = file {
                points::at(points::BUILD_FILE);
                writer.write(&path, &file)?;
            }
        }
        if let Some(from) = from
            && let Some((_, from_root)) = self.open_generation(&from.binding)?
        {
            let tracked = Tracked::of(trees, target)?;
            let seen = Tracked::of(trees, &from.seen)?;
            carry(&from_root, &mut writer, &seen, &tracked, &self.settings)?;
        }
        let written = std::mem::take(&mut writer.written);
        drop(writer);
        points::at(points::BUILD_WRITTEN);
        let records = copy.area.records();
        let taken = records.start(generation, &self.settings.stamp)?;
        // A record that cannot be written costs the first save a full read, never the build its result.
        let _ = records.keep(generation, &Record { tree: target.clone(), taken, files: written });
        flush(&root, &self.settings.caches)?;
        copy.area.slots.sync().map_err(Error::io("flush the slots"))?;
        sys::fence(&copy.area.slots).map_err(Error::io("flush the drive"))?;
        Ok(Some(Entry::Generation(identity).binding()))
    }
}

/// Logs the number, makes the empty slot, and logs its identity. `None` when the slot's path is taken.
fn make_slot(copy: &Copy, generation: GenId) -> Result<Option<(Dir, Identity)>> {
    copy.area.log(generation, None)?;
    points::at(points::BUILD_LOGGED);
    let name = area::name_of(generation);
    let io = |e| Error::io(format!("make slot {generation}"))(e);
    if !copy.area.slots.mkdir_at(&name, DIR_MODE).map_err(io)? {
        return Ok(None);
    }
    let identity = Identity::of(copy.area.id, &copy.area.slots, &name)?
        .ok_or_else(|| Error::NotFound(format!("slot {generation} vanished")))?;
    points::at(points::BUILD_SLOT);
    copy.area.log(generation, Some(&identity))?;
    let root = copy.area.slots.open_at(&name).map_err(io)?;
    if root.stat().map_err(io)?.ino != identity.ino {
        return Ok(None);
    }
    Ok(Some((root, identity)))
}

/// Carries the untracked and ignored entries of the previous generation that the new tree does not track, or lie over
/// or under. These are a person's or an agent's files, so each is carried on its own, with its stat checked before
/// and after the copy: one that moved in between stays where it was, and that generation's captures save it. A
/// declared cache is carried whole where the volume clones, and left for its tool to rebuild where it does not; the
/// walk does not enter it. A cache directory that holds tracked files is entered, and what it holds beside them is
/// carried the same way.
fn carry(from: &Dir, writer: &mut Writer, seen: &Tracked, target: &Tracked, settings: &super::Settings) -> Result<()> {
    let rules = Rules { ignores: settings.ignores.clone(), caches: &settings.caches, tracked: seen };
    let listing = walk(from, &rules, &mut |_, _, _| Ok(()))?;
    for listed in &listing.entries {
        let carried = matches!(listed.class, Class::Untracked | Class::Ignored | Class::Cache);
        if !carried || target.clashes(&listed.path) {
            continue;
        }
        match (listed.stat.kind, listed.class == Class::Cache) {
            (Kind::Dir, true) => carry_cache(from, writer, listed)?,
            (Kind::Dir, false) => writer.make_dirs(&listed.path)?,
            (Kind::File | Kind::Symlink, _) => carry_file(from, writer, listed)?,
            (Kind::Special, _) => {}
        }
    }
    Ok(())
}

fn carry_file(from: &Dir, writer: &mut Writer, listed: &Listed) -> Result<()> {
    let io = |e| Error::io(&listed.path)(e);
    let Some((from_dir, name)) = from.parent_of(&listed.path).map_err(io)? else { return Ok(()) };
    if !same(from_dir.stat_at(&name).map_err(io)?, &listed.stat) {
        return Ok(());
    }
    let (to_dir, to_name) = writer.parent(&listed.path)?;
    copy_entry(&from_dir, &name, to_dir, &to_name, &listed.stat).map_err(io)?;
    if !same(from_dir.stat_at(&name).map_err(io)?, &listed.stat) {
        to_dir.unlink_at(&to_name).map_err(io)?;
    }
    Ok(())
}

/// Clones a declared cache directory whole. Where the volume cannot clone, the cache is left for its tool.
fn carry_cache(from: &Dir, writer: &mut Writer, listed: &Listed) -> Result<()> {
    let io = |e| Error::io(&listed.path)(e);
    let Some((from_dir, name)) = from.parent_of(&listed.path).map_err(io)? else { return Ok(()) };
    let (to_dir, to_name) = writer.parent(&listed.path)?;
    match from_dir.clone_dir_to(&name, to_dir, &to_name) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error().is_some_and(|n| [libc::ENOTSUP, libc::EXDEV, libc::EOPNOTSUPP].contains(&n)) => {
            Ok(())
        }
        Err(e) => Err(io(e)),
    }
}

fn same(now: Option<Stat>, listed: &Stat) -> bool {
    now.is_some_and(|now| {
        (now.ino, now.size, now.mtime, now.ctime) == (listed.ino, listed.size, listed.mtime, listed.ctime)
    })
}

/// Clones an entry down the file ladder, keeping its mode and time so a tool sees the same file it made.
fn copy_entry(from: &Dir, name: &CStr, to: &Dir, to_name: &CStr, stat: &Stat) -> std::io::Result<()> {
    if stat.kind == Kind::Symlink {
        return to.symlink_at(&from.read_link_at(name)?, to_name);
    }
    clone::clone_file_at(At::new(from, name), At::new(to, to_name), stat.mode as libc::mode_t, clone::file_ladder())?;
    to.set_mtime_at(to_name, stat.mtime)
}

/// A build's root, the directories opened under it while writing, and how each tree file looked once written.
struct Writer<'a> {
    root: &'a Dir,
    open: BTreeMap<String, Dir>,
    written: HashMap<String, Seen>,
}

impl<'a> Writer<'a> {
    fn new(root: &'a Dir) -> Self {
        Self { root, open: BTreeMap::new(), written: HashMap::new() }
    }

    /// Writes one file of the tree, making its parent directories.
    fn write(&mut self, path: &str, file: &File) -> Result<()> {
        let (dir, name) = self.parent(path)?;
        let io = |e| Error::io(format!("write {path}"))(e);
        let stat = match file.kind {
            FileKind::Symlink => dir.symlink_at(&file.bytes, &name).and_then(|()| dir.stat_at(&name)).map_err(io)?,
            FileKind::Normal | FileKind::Executable => {
                let mode = if file.kind == FileKind::Executable { 0o755 } else { 0o644 };
                let made = dir.create_file_at(&name, &file.bytes, mode).map_err(io)?;
                Some(Stat::from(&made.metadata().map_err(io)?))
            }
        };
        if let Some(stat) = stat {
            self.written.insert(path.to_string(), Seen::of(&stat));
        }
        Ok(())
    }

    /// The open directory holding `path`, made with its parents if missing, and the final name.
    fn parent(&mut self, path: &str) -> Result<(&Dir, CString)> {
        let (dir, name) = match path.rsplit_once('/') {
            Some((dir, name)) => (Some(dir), name),
            None => (None, path),
        };
        let name = sys::cstring(name.as_bytes())?;
        match dir {
            None => Ok((self.root, name)),
            Some(dir) => {
                self.make_dirs(dir)?;
                Ok((&self.open[dir], name))
            }
        }
    }

    /// Makes `dir` and its parents. A build only ever writes into directories it made, so anything else in the way
    /// is refused.
    fn make_dirs(&mut self, dir: &str) -> Result<()> {
        if self.open.contains_key(dir) {
            return Ok(());
        }
        let (parent, name) = match dir.rsplit_once('/') {
            Some((parent, name)) => {
                self.make_dirs(parent)?;
                (&self.open[parent], name)
            }
            None => (self.root, dir),
        };
        let name = sys::cstring(name.as_bytes())?;
        let io = |e| Error::io(format!("make {dir}"))(e);
        parent.mkdir_at(&name, DIR_MODE).map_err(io)?;
        let opened = parent.open_at(&name).map_err(io)?;
        self.open.insert(dir.to_string(), opened);
        Ok(())
    }
}

/// Makes a build durable before a record names it: every file and directory flushed. Files inside declared caches
/// are not flushed one by one: a cache lost to a power cut is rebuilt by its tool.
fn flush(root: &Dir, caches: &Caches) -> Result<()> {
    let tracked = Tracked::default();
    let rules = Rules { ignores: std::sync::Arc::new(super::ignores::NoIgnores), caches, tracked: &tracked };
    let mut dirs = vec![];
    walk(root, &rules, &mut |dir, name, listed| {
        if listed.stat.kind == Kind::File && !caches.contains(&listed.path) {
            let file = dir.open_file_at(name).map_err(Error::io(&listed.path))?;
            file.sync_all().map_err(Error::io(&listed.path))?;
        }
        Ok(())
    })?
    .entries
    .iter()
    .filter(|e| e.stat.kind == Kind::Dir && !caches.contains(&e.path))
    .for_each(|e| dirs.push(e.path.clone()));
    for path in dirs {
        if let Some((parent, name)) = root.parent_of(&path).map_err(Error::io(&path))? {
            parent.open_at(&name).and_then(|dir| dir.sync()).map_err(Error::io(&path))?;
        }
    }
    root.sync().map_err(Error::io("flush a build"))
}
