//! What a save has to read: the paths written since the last one, when something says which, or the whole copy.
//!
//! A path list is only a hint, so anything a hint cannot be trusted for is `Unknown`, a walk of the copy's live
//! generation: a tool that names no paths (a shell command, an MCP tool), a path that cannot be mapped to a tree path,
//! and a journal that may have lost an entry.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::ids::GenId;

/// What may have changed in a copy since its last save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dirty {
    /// Anything: the save walks the live generation.
    Unknown,
    /// Only these paths, each in the generation it was written in. A path that names a directory stands for
    /// everything under it.
    Paths(BTreeSet<Touched>),
}

/// A path written in one generation of a copy.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Touched {
    pub generation: GenId,
    /// A tree path: `/`-separated, relative to the generation's root.
    pub path: String,
}

impl Dirty {
    /// Nothing was written.
    pub fn nothing() -> Self {
        Self::Paths(BTreeSet::new())
    }

    pub fn is_nothing(&self) -> bool {
        matches!(self, Self::Paths(paths) if paths.is_empty())
    }

    /// What either says may have changed.
    pub fn with(self, other: &Dirty) -> Dirty {
        match (self, other) {
            (Self::Paths(mut paths), Self::Paths(more)) => {
                paths.extend(more.iter().cloned());
                Self::Paths(paths)
            }
            _ => Self::Unknown,
        }
    }

    /// Whether everything `other` says may have changed, this says too.
    pub fn covers(&self, other: &Dirty) -> bool {
        match (self, other) {
            (Self::Unknown, _) => true,
            (Self::Paths(_), Self::Unknown) => false,
            (Self::Paths(paths), Self::Paths(more)) => more.is_subset(paths),
        }
    }

    /// The tree paths written in `generation`, or `None` when the whole generation must be read.
    pub fn paths_in(&self, generation: GenId) -> Option<BTreeSet<String>> {
        match self {
            Self::Unknown => None,
            Self::Paths(paths) => {
                Some(paths.iter().filter(|touched| touched.generation == generation).map(|t| t.path.clone()).collect())
            }
        }
    }
}

/// Where a copy's generations are on disk: every folder of the copy, so a path in none of them is not the copy's.
pub struct Roots {
    pub generations: Vec<(GenId, PathBuf)>,
    /// The file system matches names without regard to case, as macOS and Windows do by default.
    pub fold_case: bool,
}

/// Maps the paths a hook says its tool call wrote to the generations they are in. `None`, a tool that names no paths,
/// is `Unknown`, and so is any path that is not absolute, cannot be resolved, is a generation's root, or is not a
/// tree path. A path in no generation is not the copy's and drops out. A path inside a nested repository or a
/// submodule stands for its root, which the tree holds as one entry; one inside a generation's own `.git` drops out.
/// Ignore rules are left to the capture, which applies them per path as a walk does: an ignored path that is tracked
/// must still be saved.
pub fn normalise(written: Option<&[PathBuf]>, roots: &Roots) -> Dirty {
    let Some(written) = written else { return Dirty::Unknown };
    let fold_case = roots.fold_case;
    let roots: Vec<(GenId, PathBuf)> = roots
        .generations
        .iter()
        .filter_map(|(generation, root)| Some((*generation, std::fs::canonicalize(root).ok()?)))
        .collect();
    let mut paths = BTreeSet::new();
    for path in written {
        match map(path, &roots, fold_case) {
            Mapped::In(touched) => {
                paths.insert(touched);
            }
            Mapped::NotTheCopys => {}
            Mapped::Unknown => return Dirty::Unknown,
        }
    }
    Dirty::Paths(paths)
}

enum Mapped {
    In(Touched),
    NotTheCopys,
    Unknown,
}

fn map(path: &Path, roots: &[(GenId, PathBuf)], fold_case: bool) -> Mapped {
    let Some(resolved) = resolve(path) else { return Mapped::Unknown };
    let Some((generation, root, rest)) = roots.iter().find_map(|(generation, root)| {
        let rest = strip_root(&resolved, root, fold_case)?;
        Some((*generation, root, rest))
    }) else {
        return Mapped::NotTheCopys;
    };
    let mut parts: Vec<&str> = vec![];
    for part in &rest {
        let Some(part) = part.to_str() else { return Mapped::Unknown };
        parts.push(part);
    }
    match parts.first() {
        None => return Mapped::Unknown,
        Some(first) if is_git_dir(first, fold_case) => return Mapped::NotTheCopys,
        Some(_) => {}
    }
    // The shallowest folder holding a `.git` is a nested repository or a submodule: the tree holds it as one entry.
    let mut at = root.clone();
    for (depth, part) in parts.iter().enumerate().take(parts.len() - 1) {
        at.push(part);
        if at.join(".git").symlink_metadata().is_ok() || is_git_dir(parts[depth + 1], fold_case) {
            parts.truncate(depth + 1);
            break;
        }
    }
    Mapped::In(Touched { generation, path: parts.join("/") })
}

/// `path` with every link and `..` resolved, as far as it exists: the rest is appended as written, so a path a tool
/// removed still maps. `None` when it is relative or what does not exist climbs with `..`. Each `..` means what it
/// means to the file system: on Windows it takes away the name before it, whether or not that exists, as it did for
/// the tool that wrote there.
fn resolve(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut existing = path;
    let mut missing = vec![];
    let resolved = loop {
        match std::fs::canonicalize(existing) {
            Ok(resolved) => break resolved,
            Err(_) => {
                missing.push(existing.file_name()?);
                existing = existing.parent()?;
            }
        }
    };
    let mut out = resolved;
    for part in missing.iter().rev() {
        match Path::new(part).components().next() {
            Some(Component::Normal(_)) => out.push(part),
            _ => return None,
        }
    }
    Some(out)
}

/// The components of `path` under `root`, comparing names as the file system does.
fn strip_root<'a>(path: &'a Path, root: &Path, fold_case: bool) -> Option<Vec<&'a OsStr>> {
    let mut parts = path.components();
    for want in root.components() {
        let have = parts.next()?;
        let same = match fold_case {
            true => {
                unicase::UniCase::new(have.as_os_str().to_string_lossy())
                    == unicase::UniCase::new(want.as_os_str().to_string_lossy())
            }
            false => have == want,
        };
        if !same {
            return None;
        }
    }
    Some(parts.map(|part| part.as_os_str()).collect())
}

fn is_git_dir(name: &str, fold_case: bool) -> bool {
    match fold_case {
        true => name.eq_ignore_ascii_case(".git"),
        false => name == ".git",
    }
}

#[cfg(test)]
mod tests;
