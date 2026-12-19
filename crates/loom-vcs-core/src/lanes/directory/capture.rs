//! Reading a generation into trees: its tracked and untracked files into the change's side, its ignored files that are
//! not caches into a tree of their own, and an entry loom did not make into a backup.
//!
//! A path that was busy, unreadable, or under a directory the walk could not read keeps its value in the tree the
//! capture starts from: a capture never infers a deletion from what it could not see.

use std::collections::HashSet;
use std::ffi::CStr;
use std::sync::Arc;

use super::DirectoryBackend;
use super::binding::Entry;
use super::ignores::{Caches, NoIgnores};
use super::read::{Read, read_entry};
use super::sys::{Dir, Kind};
use super::walk::{Class, Listed, Listing, Rules, Tracked, walk};
use crate::lanes::backend::Capture;
use crate::lanes::history::{File, Trees};
use crate::lanes::ids::TreeId;
use crate::lanes::lane::{Binding, Gen};
use crate::{Error, Result};

/// What a read found: the edits against the tree it started from, and the paths it saw.
#[derive(Default)]
struct Found {
    edits: Vec<(String, Option<File>)>,
    seen: HashSet<String>,
}

impl DirectoryBackend {
    pub(super) fn capture_generation(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<TreeId> {
        let Some((_, root)) = self.open_generation(&generation.binding)? else {
            return Err(Error::NotFound(format!("generation {} is in none of its places", generation.id)));
        };
        let (tree, _) = self.read_generation(trees, &root, since, mode)?;
        Ok(tree)
    }

    /// Reads the generation under `root` against `since`, and returns the tree and the walk.
    pub(super) fn read_generation(
        &self,
        trees: &mut dyn Trees,
        root: &Dir,
        since: &TreeId,
        mode: Capture,
    ) -> Result<(TreeId, Listing)> {
        let tracked = Tracked::of(trees, since)?;
        let rules = Rules { ignores: self.settings.ignores.clone(), caches: &self.settings.caches, tracked: &tracked };
        let mut found = Found::default();
        let listing = walk(root, &rules, &mut |dir, name, listed| {
            if !matches!(listed.class, Class::Tracked | Class::Untracked) {
                return Ok(());
            }
            found.seen.insert(listed.path.clone());
            read_one(trees, since, dir, name, listed, &mut found)
        })?;
        if mode == Capture::Whole {
            for path in tracked.files.keys() {
                if !found.seen.contains(path) && !listing.is_unknown(path) {
                    found.edits.push((path.clone(), None));
                }
            }
        }
        Ok((trees.edit(since, &found.edits)?, listing))
    }

    pub(super) fn archive_generation(&mut self, trees: &mut dyn Trees, generation: &Gen) -> Result<Option<TreeId>> {
        let Some((_, root)) = self.open_generation(&generation.binding)? else { return Ok(None) };
        let tracked = Tracked::of(trees, &generation.seen)?;
        let rules = Rules { ignores: self.settings.ignores.clone(), caches: &self.settings.caches, tracked: &tracked };
        let empty = trees.empty_tree()?;
        let mut found = Found::default();
        walk(&root, &rules, &mut |dir, name, listed| {
            if listed.class != Class::Ignored || self.settings.caches.contains(&listed.path) {
                return Ok(());
            }
            read_one(trees, &empty, dir, name, listed, &mut found)
        })?;
        if found.edits.is_empty() {
            return Ok(None);
        }
        trees.edit(&empty, &found.edits).map(Some)
    }

    /// Reads everything an entry holds, whatever the ignore rules say, into a tree of its own. An entry that is no
    /// longer where it was found gives the empty tree: what moved it took it along.
    pub(super) fn capture_foreign(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId> {
        let identity = super::binding::identity_of(entry)?;
        let copy = self.copy_of(&identity)?;
        let empty = trees.empty_tree()?;
        let place = match Entry::of(entry)? {
            Entry::Foreign { at, .. } => {
                let (dir, name) = copy.area.at(&at)?;
                (dir.try_clone().map_err(Error::io(&at))?, name)
            }
            Entry::Generation(_) => match copy.find(&identity)? {
                Some((dir, name)) => (dir.try_clone().map_err(Error::io("open a generation's parent"))?, name),
                None => return Ok(empty),
            },
        };
        let (parent, name) = place;
        if super::identity::Identity::of(identity.area, &parent, &name)? != Some(identity) {
            return Ok(empty);
        }
        let (tracked, caches) = (Tracked::default(), Caches::default());
        let rules = Rules { ignores: Arc::new(NoIgnores), caches: &caches, tracked: &tracked };
        let mut found = Found::default();
        let at = name.to_string_lossy().into_owned();
        match parent.stat_at(&name).map_err(Error::io(&at))? {
            Some(stat) if stat.kind == Kind::Dir => {
                let root = parent.open_at(&name).map_err(Error::io(&at))?;
                walk(&root, &rules, &mut |dir, name, listed| read_one(trees, &empty, dir, name, listed, &mut found))?;
            }
            Some(stat) => {
                let listed = Listed { path: at, stat, class: Class::Untracked };
                read_one(trees, &empty, &parent, &name, &listed, &mut found)?;
            }
            None => {}
        }
        trees.edit(&empty, &found.edits)
    }
}

/// Reads one file or link, and records an edit where it differs from `since`. A busy or unreadable path keeps its
/// value in `since`.
fn read_one(
    trees: &dyn Trees,
    since: &TreeId,
    dir: &Dir,
    name: &CStr,
    listed: &Listed,
    found: &mut Found,
) -> Result<()> {
    if !matches!(listed.stat.kind, Kind::File | Kind::Symlink) {
        return Ok(());
    }
    match read_entry(dir, name, &listed.stat).map_err(Error::io(&listed.path))? {
        Read::File(file) => {
            if trees.file(since, &listed.path)?.as_ref() != Some(&file) {
                found.edits.push((listed.path.clone(), Some(file)));
            }
        }
        Read::Busy => {}
        Read::Gone => {
            found.seen.remove(&listed.path);
        }
    }
    Ok(())
}
