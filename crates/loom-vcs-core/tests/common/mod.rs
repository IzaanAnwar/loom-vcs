#![allow(dead_code)]

#[cfg(feature = "test-fault")]
pub mod power;

use std::path::{Path, PathBuf};

use loom_vcs_core::engine::{BackendKind, Identity, Provenance, Repo, StoreOptions};

pub const TIME: &str = "2026-01-02T03:04:05Z";

pub fn opts(seed: u64) -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "Test Person".into(), email: "person@example.com".into() },
        fixed_time: Some(TIME.into()),
        id_seed: Some(seed),
        keep: Default::default(),
    }
}

pub fn prov(agent: &str) -> Provenance {
    [("loom.agent".to_string(), agent.to_string()), ("loom.via".to_string(), "test".to_string())].into()
}

/// A store plus one working-copy directory in a scratch directory.
pub struct Env {
    pub dir: tempfile::TempDir,
    pub store: Repo,
}

impl Env {
    pub fn new(kind: BackendKind) -> Self {
        Self::with_seed(kind, 7)
    }

    pub fn with_seed(kind: BackendKind, seed: u64) -> Self {
        let dir = loom_vcs_fixtures::scratch();
        let store = Repo::init(&dir.path().join("store"), kind, &opts(seed)).expect("init store");
        Self { dir, store }
    }

    pub fn wc_path(&self, name: &str) -> PathBuf {
        let p = self.dir.path().join("copies").join(name);
        std::fs::create_dir_all(&p).expect("wc dir");
        p
    }

    /// Opens the store again, as another process would. Its change ids come from fresh randomness, so they never
    /// repeat ids the first handle generated.
    pub fn reopen(&self) -> Repo {
        Repo::open(self.store.root(), &StoreOptions { id_seed: None, ..opts(0) }).expect("reopen")
    }
}

pub fn file(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

/// Runs `$body` once for the git backend and, with the `native-store` feature, once for the frozen native store.
#[macro_export]
macro_rules! both_backends {
    ($name:ident, |$kind:ident| $body:block) => {
        mod $name {
            use super::*;
            fn run($kind: loom_vcs_core::engine::BackendKind) $body
            #[test]
            fn git() {
                run(loom_vcs_core::engine::BackendKind::Git)
            }
            #[cfg(feature = "native-store")]
            #[test]
            fn native() {
                run(loom_vcs_core::engine::BackendKind::Native)
            }
        }
    };
}
