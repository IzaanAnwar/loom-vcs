//! Building a generation privately in its slot. The number is logged before the slot exists and the identity after.
//! The previous generation is cloned into the slot, a directory per call where the volume clones directories; where it
//! cannot, its untracked files go down the file ladder one by one. Then every cloned entry is checked against what the
//! previous generation holds now, and only the tracked files the target changes, or that cannot be vouched for, are
//! written. The build is made durable before it is returned, with one barrier on the volume. Nothing here is ever at
//! the copy's name.
//!
//! A cloned tracked file is kept only while the previous generation's stat record still holds for its source, so its
//! bytes are the recorded ones, and the operation's look saw no other process able to write it without moving its
//! stamps. The look ends before the clone; a process that starts writing a source that way after it can leave bytes in
//! the clone that the build's record vouches for, as the stat record's residue states. A cloned untracked or ignored file is kept
//! only while its source's stamps are older than the volume's stamp taken before the clone: one written meanwhile stays
//! where it was, and that generation's captures save it. The build writes the generation's stat record from what it
//! wrote and what it kept, stamped after the last write, so the first save reads none of it back. Carried untracked
//! files are not in it: that save reads them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};

use super::binding::Entry;
use super::identity::Identity;
use super::stats::{Record, Seen};
use super::sys::{self, Dir, Kind, Stat, Time};
use super::walk::{Class, Rules, Tracked, walk};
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
        let records = copy.area.records();
        let mut writer = Writer::new(&root);
        let mut kept = HashSet::new();
        if let Some(from) = from
            && let Some((from_copy, from_root)) = self.open_generation(&from.binding)?
        {
            let before = records.start(generation, &self.settings.stamp)?;
            let last = from_copy.area.records().of(from.id, &from.seen, before)?;
            let seen = Tracked::of(trees, &from.seen)?;
            let rules = Rules { ignores: self.settings.ignores.clone(), caches: &self.settings.caches, tracked: &seen };
            replicate(&from_root, &mut writer, &rules)?;
            let writable = self.look.writable.get(&super::binding::identity_of(&from.binding)?);
            let unchanged = match &last {
                Some(_) => unchanged(trees, &from.seen, target, &seen)?,
                None => HashSet::new(),
            };
            let unchanged = unchanged.into_iter().filter(|path| writable.is_none_or(|w| !w.contains(path))).collect();
            let sources = Sources { last: last.as_ref(), before, unchanged, target: Tracked::of(trees, target)? };
            kept = sift(&from_root, &mut writer, &rules, &sources)?;
        }
        let empty = trees.empty_tree()?;
        for (path, file) in trees.diff(&empty, target)? {
            if let Some(file) = file
                && !kept.contains(&path)
            {
                points::at(points::BUILD_FILE);
                writer.write(&path, &file)?;
            }
        }
        let written = std::mem::take(&mut writer.written);
        drop(writer);
        points::at(points::BUILD_WRITTEN);
        let taken = records.start(generation, &self.settings.stamp)?;
        // A record that cannot be written costs the first save a full read, never the build its result.
        let _ = records.keep(generation, &Record { tree: target.clone(), taken, files: written });
        copy.area.watches().set(generation, 0).map_err(Error::io(format!("watch generation {generation}")))?;
        sys::flush_volume(&copy.area.slots).map_err(Error::io("flush a build"))?;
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

/// Clones the previous generation into the empty slot: each top-level entry in one call where the volume clones
/// directories. Elsewhere its untracked and ignored files go down the file ladder one by one, and a declared cache the
/// volume cannot clone is left for its tool to rebuild.
fn replicate(from: &Dir, writer: &mut Writer, rules: &Rules) -> Result<()> {
    let names = from.names().map_err(Error::io("list the previous generation"))?;
    let mut whole = HashSet::new();
    for name in names {
        match from.clone_dir_to(&name, writer.root, &name) {
            Ok(()) => {}
            Err(e) if refused(&e) || sys::is_missing(&e) => continue,
            Err(e) => return Err(Error::io(format!("clone {name:?}"))(e)),
        }
        whole.insert(String::from_utf8_lossy(name.to_bytes()).into_owned());
    }
    let listing = walk(from, rules, &mut |_, _, _| Ok(()))?;
    for listed in &listing.entries {
        // Where the volume cannot clone a directory, a tracked file is written from the store: one write, where a copy
        // down the file ladder reads it and writes it.
        if whole.contains(listed.path.split('/').next().unwrap_or_default())
            || (listed.class == Class::Tracked && listed.stat.kind != Kind::Dir)
        {
            continue;
        }
        let io = |e| Error::io(&listed.path)(e);
        if listed.stat.kind == Kind::Dir && listed.class != Class::Cache {
            writer.make_dirs(&listed.path)?;
            continue;
        }
        let Some((from_dir, name)) = from.parent_of(&listed.path).map_err(io)? else { continue };
        let (to_dir, to_name) = writer.parent(&listed.path)?;
        let made = match listed.stat.kind {
            Kind::Dir => from_dir.clone_dir_to(&name, to_dir, &to_name),
            Kind::File | Kind::Symlink => copy_entry(&from_dir, &name, to_dir, &to_name, &listed.stat),
            Kind::Special => Ok(()),
        };
        match made {
            Err(e) if !refused(&e) && !sys::is_missing(&e) => return Err(io(e)),
            _ => {}
        }
    }
    Ok(())
}

/// The tracked files of `seen` that `target` keeps as they are.
fn unchanged(trees: &dyn Trees, seen: &TreeId, target: &TreeId, tracked: &Tracked) -> Result<HashSet<String>> {
    let changed: HashSet<String> = trees.diff(seen, target)?.into_iter().map(|(path, _)| path).collect();
    Ok(tracked.files.keys().filter(|path| !changed.contains(*path)).cloned().collect())
}

/// What a cloned entry is checked against.
struct Sources<'a> {
    /// The previous generation's stat record, when it holds the tree that generation was last seen with.
    last: Option<&'a Record>,
    /// The volume's stamp taken before the clone.
    before: Time,
    /// The tracked files the target keeps as they are and no process was seen able to write unseen.
    unchanged: HashSet<String>,
    target: Tracked,
}

/// Checks every cloned entry against its source in the previous generation, as it is now, and removes each one that
/// cannot be kept: a tracked file the target changes or the record cannot vouch for, an untracked file written since
/// the clone began, and anything in the way of the target. Returns the tracked files kept, each recorded as cloned.
fn sift(from: &Dir, writer: &mut Writer, rules: &Rules, sources: &Sources) -> Result<HashSet<String>> {
    let mut source = Mirror { root: from, open: HashMap::new() };
    let (mut kept, mut gone) = (HashSet::new(), vec![]);
    let listing = walk(writer.root, rules, &mut |_, _, _| Ok(()))?;
    for listed in listing.entries {
        let now = source.stat(&listed.path).map_err(Error::io(format!("stat {}", listed.path)))?;
        let as_cloned = now.is_some_and(|now| {
            (now.kind, now.size, now.mtime) == (listed.stat.kind, listed.stat.size, listed.stat.mtime)
        });
        let keep = match (listed.stat.kind, listed.class) {
            (Kind::Dir, _) => !sources.target.covers(&listed.path),
            (Kind::Special, _) => false,
            (_, Class::Tracked) => {
                as_cloned
                    && sources.unchanged.contains(&listed.path)
                    && sources.last.zip(now).is_some_and(|(last, now)| last.holds(&listed.path, &now))
            }
            _ => {
                as_cloned
                    && !sources.target.clashes(&listed.path)
                    && now.is_some_and(|now| now.mtime.max(now.ctime) < sources.before)
            }
        };
        if !keep {
            gone.push(listed.path);
        } else if listed.class == Class::Tracked && listed.stat.kind != Kind::Dir {
            writer.written.insert(listed.path.clone(), Seen::of(&listed.stat));
            kept.insert(listed.path);
        }
    }
    let mut removed: Vec<&str> = vec![];
    for path in &gone {
        if removed.iter().any(|dir| path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))) {
            continue;
        }
        writer.remove(path)?;
        removed.push(path);
    }
    Ok(kept)
}

/// The previous generation's directories, each opened once, for looking up a cloned entry's source.
struct Mirror<'a> {
    root: &'a Dir,
    open: HashMap<String, Option<Dir>>,
}

impl Mirror<'_> {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<Stat>> {
        let Some((parent, name)) = path.rsplit_once('/') else {
            return self.root.stat_at(&cname(path)?);
        };
        if !self.open.contains_key(parent) {
            let dir = match self.root.parent_of(&format!("{parent}/.")) {
                Ok(found) => found.map(|(dir, _)| dir),
                Err(e) if sys::is_missing(&e) => None,
                Err(e) => return Err(e),
            };
            self.open.insert(parent.to_string(), dir);
        }
        match &self.open[parent] {
            Some(dir) => dir.stat_at(&cname(name)?),
            None => Ok(None),
        }
    }
}

fn cname(name: &str) -> std::io::Result<CString> {
    sys::cstring(name.as_bytes()).map_err(|e| std::io::Error::other(e.to_string()))
}

/// The errors of a volume that cannot clone what was asked, as opposed to an entry that cannot be cloned.
fn refused(e: &std::io::Error) -> bool {
    e.raw_os_error().is_some_and(|n| [libc::ENOTSUP, libc::EXDEV, libc::EOPNOTSUPP].contains(&n))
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
                sys::flush_file(&made).map_err(io)?;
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

    /// Makes `dir` and its parents, or opens them where the clone holds them. The sift removed anything else in the
    /// way, so whatever is there now is refused.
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

    /// Removes the entry at `path` in the slot, and all it holds.
    fn remove(&mut self, path: &str) -> Result<()> {
        let io = |e| Error::io(format!("remove {path} from a build"))(e);
        let Some((dir, name)) = self.root.parent_of(path).map_err(io)? else { return Ok(()) };
        remove_entry(&dir, &name).map_err(io)?;
        let under = format!("{path}/");
        self.open.retain(|open, _| open != path && !open.starts_with(&under));
        Ok(())
    }
}

/// Removes `name` and, for a directory, everything under it. Only ever called inside a build's own slot.
fn remove_entry(dir: &Dir, name: &CStr) -> std::io::Result<()> {
    match dir.stat_at(name)? {
        None => Ok(()),
        Some(stat) if stat.kind == Kind::Dir => {
            let inner = dir.open_at(name)?;
            for child in inner.names()? {
                remove_entry(&inner, &child)?;
            }
            dir.rmdir_at(name)
        }
        Some(_) => dir.unlink_at(name),
    }
}
