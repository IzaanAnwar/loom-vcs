#![allow(dead_code)]

#[cfg(feature = "test-fault")]
pub mod other;
#[cfg(feature = "test-fault")]
pub mod power;

use std::path::{Path, PathBuf};

use loom_vcs_core::engine::{BackendKind, Identity, Landed, Landing, Provenance, Repo, StoreOptions};
use loom_vcs_core::lanes::ids::ChangeId;
use loom_vcs_core::network::Network;

pub const TIME: &str = "2026-01-02T03:04:05Z";

pub fn opts(seed: u64) -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "Test Person".into(), email: "person@example.com".into() },
        fixed_time: Some(TIME.into()),
        id_seed: Some(seed),
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    }
}

/// The landings of a store whose changes never reached trunk.
pub struct NoLandings;

impl Landed for NoLandings {
    fn landed(&self, _: &ChangeId) -> loom_vcs_core::Result<Option<Landing>> {
        Ok(None)
    }
}

pub fn prov(agent: &str) -> Provenance {
    [("loom-vcs.agent".to_string(), agent.to_string()), ("loom-vcs.via".to_string(), "test".to_string())].into()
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

/// Runs `$body` as a test on the git-backend store; a new commit store would add its own test here.
#[macro_export]
macro_rules! store_test {
    ($name:ident, |$kind:ident| $body:block) => {
        mod $name {
            use super::*;
            fn run($kind: loom_vcs_core::engine::BackendKind) $body
            #[test]
            fn git() {
                run(loom_vcs_core::engine::BackendKind::Git)
            }
        }
    };
}
