//! Where generations live for a test, and what other processes do there: the memory backend with its outside world,
//! or real directories in a scratch folder with the test process acting as the other processes.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use loom_vcs_core::Result;
use loom_vcs_core::lanes::backend::{CopyBackend, HeldBy, Measure};
use loom_vcs_core::lanes::directory::ignores::{Caches, IgnoreRules};
use loom_vcs_core::lanes::directory::{DirectoryBackend, Settings};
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
    /// No read of `path` in `generation` can open it from now on.
    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()>;
    /// Another process moves whatever is at a slot path away and puts its own entry there.
    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()>;
    /// A process starts holding the generation.
    fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()>;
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

    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()> {
        Outside::make_unreadable(self, generation, path)
    }

    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        Outside::replace_slot(self, place, generation, files)
    }

    fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()> {
        Outside::hold(self, generation, how)
    }
}

/// Real directories in a scratch folder. Its clock stands far past every file's timestamps, so no read is racy unless
/// a test sets the clock itself.
#[derive(Clone)]
pub struct Directory {
    scratch: Rc<tempfile::TempDir>,
    /// A second backend over the same folders: another process looking for generations.
    finder: Rc<DirectoryBackend>,
    ignored: Rc<RefCell<Vec<String>>>,
    cached: Rc<RefCell<Vec<String>>>,
    /// Where each generation another process moved away now is.
    moved: Rc<RefCell<Vec<(Binding, PathBuf)>>>,
    /// Files made unreadable: loom cannot open them, but the test still reads them as their owner would.
    unreadable: Rc<RefCell<Vec<(Binding, String)>>>,
    /// Descriptors a holder keeps open until the test ends.
    held: Rc<RefCell<Vec<std::fs::File>>>,
}

/// 2100-01-01, in nanoseconds since the Unix epoch.
const FAR_FUTURE: i128 = 4_102_444_800 * 1_000_000_000;

impl Directory {
    fn settings(scratch: &Path) -> Settings {
        let mut settings = Settings::new(scratch.join("copies"), scratch.join("areas"));
        settings.now = Arc::new(|| FAR_FUTURE);
        settings
    }

    fn name(place: &Binding) -> PathBuf {
        DirectoryBackend::path_of(place).unwrap()
    }

    fn generation(&self, generation: &Binding) -> PathBuf {
        if let Some((_, path)) = self.moved.borrow().iter().find(|(moved, _)| moved == generation) {
            return path.clone();
        }
        self.finder.find_generation(generation).unwrap().expect("the generation is at a name or in its area")
    }

    /// Moves whatever is at `path` out of loom's folders, as a process taking it for itself would, and says where.
    fn take_away(&self, path: &Path) -> Option<PathBuf> {
        let away = self.scratch.path().join("away");
        std::fs::create_dir_all(&away).unwrap();
        let to = away.join(format!("{}", std::fs::read_dir(&away).unwrap().count()));
        match std::fs::rename(path, &to) {
            Ok(()) => Some(to),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("move {} away: {e}", path.display()),
        }
    }

    fn read_as_owner(&self, generation: &Binding, path: &str) -> Option<FileBytes> {
        let file = self.generation(generation).join(path);
        if !self.unreadable.borrow().iter().any(|(g, p)| g == generation && p == path) {
            return read_file(&file);
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let bytes = read_file(&file);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        bytes
    }

    fn make_entry(path: &Path, files: &[(&str, &[u8])]) {
        std::fs::create_dir(path).unwrap();
        for (file, bytes) in files {
            write_file(&path.join(file), Some(bytes));
        }
    }
}

impl Disk for Directory {
    type Backend = DirectoryBackend;
    const MEASURE: Measure = Measure::Allocated;
    const SEES_EVERY_PROCESS: bool = false;

    fn make() -> (DirectoryBackend, Directory) {
        let scratch = tempfile::tempdir().unwrap();
        for dir in ["copies", "areas"] {
            std::fs::create_dir(scratch.path().join(dir)).unwrap();
        }
        let backend = DirectoryBackend::new(Self::settings(scratch.path()));
        let finder = Rc::new(DirectoryBackend::new(Self::settings(scratch.path())));
        let directory = Directory {
            scratch: Rc::new(scratch),
            finder,
            ignored: Rc::default(),
            cached: Rc::default(),
            moved: Rc::default(),
            unreadable: Rc::default(),
            held: Rc::default(),
        };
        (backend, directory)
    }

    fn ignore(&self, backend: &mut DirectoryBackend, prefix: &str) {
        self.ignored.borrow_mut().push(prefix.trim_end_matches('/').to_string());
        backend.settings_mut().ignores = Arc::new(Prefixes(self.ignored.borrow().clone()));
    }

    fn cache(&self, backend: &mut DirectoryBackend, prefix: &str) {
        self.cached.borrow_mut().push(prefix.to_string());
        backend.settings_mut().caches = Caches::new(self.cached.borrow().clone());
    }

    fn read_at_name(&self, _: &dyn Trees, place: &Binding, path: &str) -> Result<Option<FileBytes>> {
        Ok(read_file(&Self::name(place).join(path)))
    }

    fn read(&self, _: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>> {
        Ok(self.read_as_owner(generation, path))
    }

    fn write_at_name(&self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        write_file(&Self::name(place).join(path), bytes);
        Ok(())
    }

    fn write(&self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        write_file(&self.generation(generation).join(path), bytes);
        Ok(())
    }

    fn take_name(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let name = Self::name(place);
        self.take_away(&name);
        Self::make_entry(&name, files);
        Ok(())
    }

    fn plant_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let slot = DirectoryBackend::slot_path(place, generation)?;
        if std::fs::symlink_metadata(&slot).is_err() {
            Self::make_entry(&slot, files);
        }
        Ok(())
    }

    fn plant_prune(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let prune = DirectoryBackend::prune_path(place)?;
        let count = std::fs::read_dir(&prune).unwrap().count();
        Self::make_entry(&prune.join(format!("planted-{count}")), files);
        Ok(())
    }

    fn move_away(&self, place: &Binding, generation: &Binding) -> Result<bool> {
        let Some(path) = self.finder.find_generation(generation)? else { return Ok(false) };
        if path == Self::name(place) {
            return Ok(false);
        }
        let Some(to) = self.take_away(&path) else { return Ok(false) };
        self.moved.borrow_mut().push((generation.clone(), to));
        Ok(true)
    }

    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()> {
        let file = self.generation(generation).join(path);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        self.unreadable.borrow_mut().push((generation.clone(), path.to_string()));
        Ok(())
    }

    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let slot = DirectoryBackend::slot_path(place, generation)?;
        self.take_away(&slot);
        Self::make_entry(&slot, files);
        Ok(())
    }

    /// The test process itself holds the generation, through a descriptor whatever `how` says: it cannot change its
    /// own directory without moving every other test's too.
    fn hold(&self, generation: &Binding, _: HeldBy) -> Result<()> {
        let file = std::fs::File::open(self.generation(generation).join(".")).unwrap();
        self.held.borrow_mut().push(file);
        Ok(())
    }
}

/// Ignores each path under one of its prefixes.
struct Prefixes(Vec<String>);

impl IgnoreRules for Prefixes {
    fn chain(&self, _: &str, _: &str, _: &[u8]) -> Result<Arc<dyn IgnoreRules>> {
        Ok(Arc::new(Prefixes(self.0.clone())))
    }

    fn ignores(&self, path: &str, _: bool) -> bool {
        self.0.iter().any(|p| path == p || path.strip_prefix(p.as_str()).is_some_and(|rest| rest.starts_with('/')))
    }
}

fn read_file(path: &Path) -> Option<FileBytes> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("read {}: {e}", path.display()),
    }
}

fn write_file(path: &Path, bytes: Option<&[u8]>) {
    match bytes {
        Some(bytes) => {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        None => match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("remove {}: {e}", path.display()),
        },
    }
}
