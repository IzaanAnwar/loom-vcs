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

    /// The backend reads a generation in one call, so a deed at any file's read is done after the whole read.
    fn schedule(&mut self, hook: Hook, deed: Deed) {
        let during = match hook {
            Hook::Read(_) => During::Read,
            Hook::FindRoot => During::RemoveRoot,
        };
        let Deed::Write { generation, path, bytes } = deed;
        self.outside
            .during(during, Act::Write { generation, path: path.into(), bytes: Some(bytes.into_bytes().into()) });
    }

    fn scheduled(&self) -> usize {
        self.outside.scheduled()
    }

    fn stepping<T>(&mut self, steps: impl FnOnce() -> T) -> T {
        steps()
    }

    fn tick(&mut self) {
        panic!("the memory backend's clock moves with each write")
    }
}
