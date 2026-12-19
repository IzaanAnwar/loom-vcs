//! Branches publish never pushes to.

use crate::engine::ALWAYS_PROTECTED;

/// [`ALWAYS_PROTECTED`], trunk's branch, and the branches the store's settings and trunk's `.loom-vcs.toml` name. A
/// name ending in `/*` covers every branch under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Protected(Vec<String>);

impl Protected {
    pub fn new(trunk: &str, configured: &[String]) -> Self {
        let always = ALWAYS_PROTECTED.iter().map(|name| name.to_string());
        Self(always.chain([trunk.to_string()]).chain(configured.iter().cloned()).collect())
    }

    pub fn covers(&self, branch: &str) -> bool {
        self.0.iter().any(|name| match name.strip_suffix("/*") {
            Some(prefix) => branch.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/')),
            None => name == branch,
        })
    }

    /// The exact names, as the engine's push takes them.
    pub(crate) fn names(&self) -> Vec<&str> {
        self.0.iter().filter(|name| !name.ends_with("/*")).map(String::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trunk_the_fixed_names_and_configured_patterns_are_covered() {
        let protected = Protected::new("develop", &["release/*".to_string(), "prod".to_string()]);
        for branch in ["main", "master", "release", "develop", "prod", "release/1.2", "release/a/b"] {
            assert!(protected.covers(branch), "{branch}");
        }
        for branch in ["release-1", "releases/1", "fix-main", "prod-x"] {
            assert!(!protected.covers(branch), "{branch}");
        }
        assert!(!protected.names().contains(&"release/*"));
    }
}
