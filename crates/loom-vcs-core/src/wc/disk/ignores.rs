//! Which untracked paths are ignored, and which are declared caches.
//!
//! Ignore rules come from each directory's `.gitignore` and then `.loomignore`, so a path `.gitignore` leaves out is
//! never saved because of a `.loomignore`. The rules' syntax belongs to whoever implements [`IgnoreRules`]; the
//! directory backend only reads the files and asks. Declared caches are path prefixes a project names: build output
//! its tools rebuild, freed from retired generations at once and never saved.

use std::sync::Arc;

use crate::Result;

/// The ignore files read in each directory, in this order.
pub const IGNORE_FILES: [&str; 2] = [".gitignore", ".loomignore"];
/// Directories whose untracked content is another tool's store: carried and archived, never saved into a change.
pub const OTHER_STORES: [&str; 2] = [".git", ".jj"];

/// Ignore rules in force at one directory.
pub trait IgnoreRules: Send + Sync {
    /// The rules in force below `dir` (`""` for the root) once the ignore file `file` there, holding `bytes`, is read.
    fn chain(&self, dir: &str, file: &str, bytes: &[u8]) -> Result<Arc<dyn IgnoreRules>>;
    /// Whether `path` is ignored. Only asked of paths whose parent directories are not ignored.
    fn ignores(&self, path: &str, is_dir: bool) -> bool;
}

/// Rules that ignore nothing.
pub struct NoIgnores;

impl IgnoreRules for NoIgnores {
    fn chain(&self, _: &str, _: &str, _: &[u8]) -> Result<Arc<dyn IgnoreRules>> {
        Ok(Arc::new(NoIgnores))
    }

    fn ignores(&self, _: &str, _: bool) -> bool {
        false
    }
}

/// Declared cache directories, as paths relative to the copy's root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caches(Vec<String>);

impl Caches {
    pub fn new(dirs: impl IntoIterator<Item = String>) -> Self {
        Self(dirs.into_iter().map(|d| d.trim_end_matches('/').to_string()).filter(|d| !d.is_empty()).collect())
    }

    /// Whether `path` is a declared cache directory itself.
    pub fn is_cache_dir(&self, path: &str) -> bool {
        self.0.iter().any(|d| d == path)
    }

    /// Whether `path` is inside a declared cache directory.
    pub fn contains(&self, path: &str) -> bool {
        self.0.iter().any(|d| path.strip_prefix(d.as_str()).is_some_and(|rest| rest.starts_with('/')))
    }

    pub fn dirs(&self) -> &[String] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_holds_what_is_below_its_directory_and_nothing_beside_it() {
        let caches = Caches::new(["target/".to_string(), "web/node_modules".to_string()]);
        assert!(caches.is_cache_dir("target"));
        assert!(caches.contains("target/debug/x"));
        assert!(caches.contains("web/node_modules/a/b.js"));
        assert!(!caches.contains("target"));
        assert!(!caches.contains("targets/x"));
        assert!(!caches.contains("web/src/a.js"));
    }
}
