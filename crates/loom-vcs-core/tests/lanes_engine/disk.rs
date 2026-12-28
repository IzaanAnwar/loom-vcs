//! Where generations live for a test, and what other processes do there: the memory backend with its outside world
//! here, or real directories (`directory.rs`).

use loom_vcs_core::Result;
use loom_vcs_core::lanes::backend::{CopyBackend, HeldBy, Measure};
use loom_vcs_core::lanes::history::{FileBytes, Trees};
use loom_vcs_core::lanes::ids::GenId;
use loom_vcs_core::lanes::lane::Binding;
use loom_vcs_core::lanes::memory::{MemoryBackend, Outside};

/// A backend and the other processes acting where it keeps generations.
pub trait Disk: Clone + Sized {
    type Backend: CopyBackend;
    /// How this backend measures a generation's size.
    const MEASURE: Measure;
    /// Whether a holder scan sees every process. Real directories see only this user's processes, so whether a scan
    /// is complete depends on what else the machine runs.
    const SEES_EVERY_PROCESS: bool;

    fn make() -> (Self::Backend, Self);
    /// Paths under `prefix` are ignored from now on.
    fn ignore(&self, backend: &mut Self::Backend, prefix: &str);
    /// Paths under `prefix` are a declared cache from now on.
    fn cache(&self, backend: &mut Self::Backend, prefix: &str);

    fn read_at_name(&self, trees: &dyn Trees, place: &Binding, path: &str) -> Result<Option<FileBytes>>;
    fn read(&self, trees: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>>;
    /// A writer in the copy writes, or with `None` removes, a file.
    fn write_at_name(&self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()>;
    /// A writer holding `generation` writes into it wherever it now is.
    fn write(&self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()>;
    /// Another process puts its own entry, holding `files`, at the copy's name.
    fn take_name(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()>;
    /// Another process makes an entry at a slot path; nothing happens if the path is taken.
    fn plant_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()>;
    /// Another process makes an entry at the top of the copy's prune area.
    fn plant_prune(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()>;
    /// Another process moves a generation out of the copy's area; returns whether it found it there.
    fn move_away(&self, place: &Binding, generation: &Binding) -> Result<bool>;
    /// Another process moves a generation it holds into a slot path, never over anything.
    fn put_in_slot(&self, place: &Binding, slot: GenId, generation: &Binding) -> Result<()>;
    /// No read of `path` in `generation` can open it from now on.
    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()>;
    /// Another process moves whatever is at a slot path away and puts its own entry there.
    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()>;
    /// A process starts holding the generation.
    fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()>;
    /// Every process holding the generation lets go of it.
    fn release(&self, generation: &Binding) -> Result<()>;
}

impl Disk for Outside {
    type Backend = MemoryBackend;
    const MEASURE: Measure = Measure::Unshared;
    const SEES_EVERY_PROCESS: bool = true;

    fn make() -> (MemoryBackend, Outside) {
        let backend = MemoryBackend::new();
        let outside = backend.outside();
        (backend, outside)
    }

    fn ignore(&self, backend: &mut MemoryBackend, prefix: &str) {
        backend.ignore(prefix);
    }

    fn cache(&self, backend: &mut MemoryBackend, prefix: &str) {
        backend.cache(prefix);
    }

    fn read_at_name(&self, trees: &dyn Trees, place: &Binding, path: &str) -> Result<Option<FileBytes>> {
        Outside::read_at_name(self, trees, place, path)
    }

    fn read(&self, trees: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>> {
        Outside::read(self, trees, generation, path)
    }

    fn write_at_name(&self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        Outside::write_at_name(self, place, path, bytes)
    }

    fn write(&self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        Outside::write(self, generation, path, bytes)
    }

    fn take_name(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        Outside::take_name(self, place, files)
    }

    fn plant_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        Outside::plant_slot(self, place, generation, files)
    }

    fn plant_prune(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        Outside::plant_prune(self, place, files)
    }

    fn move_away(&self, place: &Binding, generation: &Binding) -> Result<bool> {
        Outside::move_away(self, place, generation)
    }

    fn put_in_slot(&self, place: &Binding, slot: GenId, generation: &Binding) -> Result<()> {
        Outside::put_in_slot(self, place, slot, generation)
    }

    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()> {
        Outside::make_unreadable(self, generation, path)
    }

    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        Outside::replace_slot(self, place, generation, files)
    }

    fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()> {
        Outside::hold(self, generation, how)
    }

    fn release(&self, generation: &Binding) -> Result<()> {
        Outside::release(self, generation)
    }
}
