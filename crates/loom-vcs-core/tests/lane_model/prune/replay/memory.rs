//! The memory backend, whose own hooks hold a deed until the backend reaches the call it is scheduled at.

use loom_vcs_core::lanes::memory::{Act, During, Outside};

use super::{Backend, Deed, Hook, World};
use crate::fixture::Store;

pub struct InMemory {
    outside: Outside,
}

impl World for InMemory {
    type Disk = Outside;
    const BACKEND: Backend = Backend::Memory;

    fn new(store: &mut Store<Outside>) -> Self {
        Self { outside: store.outside.clone() }
    }

    fn act(&mut self, deed: Deed) {
        let Act::Write { generation, path, bytes } = written(deed) else { unreachable!("a write") };
        self.outside.write(&generation, &path, bytes.as_deref()).unwrap();
    }

    /// The backend reads a generation in one call, so a deed at any file's read is done after the whole read.
    fn schedule(&mut self, hook: Hook, deed: Deed) {
        let during = match hook {
            Hook::Read(_) => During::Read,
            Hook::FindRoot => During::RemoveRoot,
            Hook::Moved | Hook::Unlink(_) | Hook::RmdirRoot => panic!("the memory backend has no hook {hook:?}"),
        };
        self.outside.during(during, written(deed));
    }

    fn scheduled(&self) -> usize {
        self.outside.scheduled()
    }

    fn stepping<T>(&mut self, steps: impl FnOnce() -> T) -> Option<T> {
        Some(steps())
    }

    fn tick(&mut self) {
        panic!("the memory backend's clock moves with each write")
    }
}

/// The memory backend's own act for a deed: it names files by path alone, so it only writes.
fn written(deed: Deed) -> Act {
    match deed {
        Deed::Write { generation, path, bytes } => {
            Act::Write { generation, path: path.into(), bytes: Some(bytes.into_bytes().into()) }
        }
        other => panic!("the memory backend cannot do {other:?}"),
    }
}
