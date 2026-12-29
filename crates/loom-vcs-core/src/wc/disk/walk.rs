//! The contained walk of a generation: from a held root handle, one component at a time, never through a link and never
//! across a mount, classifying every entry as tracked, untracked, ignored or a declared cache.
//!
//! A directory that cannot be opened, that changed identity between its stat and its open, or that lies on another
//! mount is not read; it is named as incomplete, and nothing under it is ever taken as deleted.

use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::sync::Arc;

use super::ignores::{Caches, IGNORE_FILES, IgnoreRules, OTHER_STORES};
use super::read::read_small;
use super::sys::{Dir, Kind, Stat};
use crate::lanes::history::{FileKind, Trees};
use crate::lanes::ids::TreeId;
use crate::{Error, Result};

/// Deeper directories are named as incomplete rather than walked.
const MAX_DEPTH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Tracked,
    Untracked,
    /// Ignored by the rules, or inside another tool's store such as a nested `.git`.
    Ignored,
    Cache,
}

/// One entry found by a walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub path: String,
    pub stat: Stat,
    pub class: Class,
}

/// What a walk found, parents before their children.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub entries: Vec<Listed>,
    /// Directories not read: unreadable, replaced while opened, on another mount, or too deep.
    pub incomplete: Vec<String>,
}

impl Listing {
    /// Whether `path` lies in a directory that was not read, so its absence proves nothing.
    pub fn is_unknown(&self, path: &str) -> bool {
        self.incomplete.iter().any(|dir| path.strip_prefix(dir.as_str()).is_some_and(|rest| rest.starts_with('/')))
    }
}

/// The paths a tree tracks, and every directory above them.
#[derive(Debug, Default)]
pub struct Tracked {
    pub files: HashMap<String, FileKind>,
    pub dirs: HashSet<String>,
}

impl Tracked {
    pub fn of(trees: &dyn Trees, tree: &TreeId) -> Result<Tracked> {
        let mut tracked = Tracked::default();
        for (path, kind) in trees.paths(tree)? {
            let mut at = path.as_str();
            while let Some((parent, _)) = at.rsplit_once('/') {
                if !tracked.dirs.insert(parent.to_string()) {
                    break;
                }
                at = parent;
            }
            tracked.files.insert(path, kind);
        }
        Ok(tracked)
    }

    /// Whether `path` is tracked, or is at, under or over a tracked path.
    pub fn clashes(&self, path: &str) -> bool {
        self.dirs.contains(path) || self.covers(path)
    }

    /// Whether a file of the tree is at `path` or at one of its parents, so no directory can stay there.
    pub fn covers(&self, path: &str) -> bool {
        let mut at = path;
        loop {
            if self.files.contains_key(at) {
                return true;
            }
            let Some((parent, _)) = at.rsplit_once('/') else { return false };
            at = parent;
        }
    }
}

/// What a walk needs to classify.
pub struct Rules<'a> {
    pub ignores: Arc<dyn IgnoreRules>,
    pub caches: &'a Caches,
    pub tracked: &'a Tracked,
}

/// Called for each entry, with the directory holding it, while that directory is open; a directory before what it
/// holds.
pub type Visit<'v> = dyn FnMut(&Dir, &CStr, &Listed) -> Result<()> + 'v;

/// Walks the tree under `root`, calling `visit` for every entry. A declared cache is listed but not entered.
pub fn walk(root: &Dir, rules: &Rules, visit: &mut Visit) -> Result<Listing> {
    walk_with(root, rules, false, visit)
}

/// Walks as `walk` does, entering declared caches too: a prune lists what they hold, without reading it.
pub fn walk_all(root: &Dir, rules: &Rules, visit: &mut Visit) -> Result<Listing> {
    walk_with(root, rules, true, visit)
}

fn walk_with(root: &Dir, rules: &Rules, into_caches: bool, visit: &mut Visit) -> Result<Listing> {
    let root_stat = root.stat().map_err(Error::io("stat a generation's root"))?;
    let mut walker = Walker { rules, mount: root_stat.mount, into_caches, listing: Listing::default(), visit };
    walker.dir(root, "", rules.ignores.clone(), None, 0)?;
    Ok(walker.listing)
}

struct Walker<'a, 'v> {
    rules: &'a Rules<'a>,
    mount: u64,
    into_caches: bool,
    listing: Listing,
    visit: &'a mut Visit<'v>,
}

impl Walker<'_, '_> {
    fn dir(
        &mut self,
        dir: &Dir,
        rel: &str,
        ignores: Arc<dyn IgnoreRules>,
        inherited: Option<Class>,
        depth: usize,
    ) -> Result<()> {
        let Ok(mut names) = dir.names() else {
            self.listing.incomplete.push(rel.to_string());
            return Ok(());
        };
        names.sort();
        let ignores = if inherited.is_some() { ignores } else { self.chain(dir, rel, ignores)? };
        for name in names {
            let path = join(rel, &name);
            if name.to_str().is_err() {
                self.listing.incomplete.push(path);
                continue;
            }
            let stat = match dir.stat_at(&name) {
                Ok(Some(stat)) => stat,
                Ok(None) => continue,
                Err(_) => {
                    self.listing.incomplete.push(path);
                    continue;
                }
            };
            let class = self.classify(&path, &name, &stat, ignores.as_ref(), inherited);
            if stat.kind != Kind::Dir {
                let listed = Listed { path, stat, class };
                (self.visit)(dir, &name, &listed)?;
                self.listing.entries.push(listed);
                continue;
            }
            if stat.mount != self.mount || depth >= MAX_DEPTH {
                self.listing.incomplete.push(path);
                continue;
            }
            let listed = Listed { path: path.clone(), stat, class };
            (self.visit)(dir, &name, &listed)?;
            self.listing.entries.push(listed);
            let skip_cache = class == Class::Cache && !self.rules.tracked.dirs.contains(&path) && !self.into_caches;
            if skip_cache {
                continue;
            }
            match dir.open_at(&name) {
                Ok(child) if child.stat().is_ok_and(|s| s.ino == stat.ino && s.mount == stat.mount) => {
                    let inherited = matches!(class, Class::Ignored | Class::Cache).then_some(class);
                    self.dir(&child, &path, ignores.clone(), inherited, depth + 1)?;
                }
                _ => self.listing.incomplete.push(path),
            }
        }
        Ok(())
    }

    fn classify(
        &self,
        path: &str,
        name: &CStr,
        stat: &Stat,
        ignores: &dyn IgnoreRules,
        inherited: Option<Class>,
    ) -> Class {
        let tracked = self.rules.tracked;
        let is_dir = stat.kind == Kind::Dir;
        if (is_dir && tracked.dirs.contains(path)) || (!is_dir && tracked.files.contains_key(path)) {
            return Class::Tracked;
        }
        if let Some(class) = inherited {
            return class;
        }
        let name = name.to_str().unwrap_or_default();
        // A tracked directory inside a declared cache is entered, and what it holds beside its tracked files is
        // still the cache's.
        if (is_dir && self.rules.caches.is_cache_dir(path)) || self.rules.caches.contains(path) {
            Class::Cache
        } else if (is_dir && OTHER_STORES.contains(&name)) || ignores.ignores(path, is_dir) {
            Class::Ignored
        } else {
            Class::Untracked
        }
    }

    /// The rules below `rel`, after its ignore files.
    fn chain(&mut self, dir: &Dir, rel: &str, mut ignores: Arc<dyn IgnoreRules>) -> Result<Arc<dyn IgnoreRules>> {
        for file in IGNORE_FILES {
            let name = super::sys::cstring(file.as_bytes())?;
            if let Some(bytes) = read_small(dir, &name).map_err(Error::io(join(rel, &name)))? {
                ignores = ignores.chain(rel, file, &bytes)?;
            }
        }
        Ok(ignores)
    }
}

pub fn join(rel: &str, name: &CStr) -> String {
    let name = name.to_string_lossy();
    if rel.is_empty() { name.into_owned() } else { format!("{rel}/{name}") }
}
