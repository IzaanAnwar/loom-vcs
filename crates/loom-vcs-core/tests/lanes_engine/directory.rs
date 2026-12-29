//! Real directories in a scratch folder, with the test process acting as the other processes.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use loom_vcs_core::Result;
use loom_vcs_core::lanes::backend::{HeldBy, Measure};
use loom_vcs_core::lanes::history::{FileBytes, Trees};
use loom_vcs_core::lanes::ids::GenId;
use loom_vcs_core::lanes::lane::Binding;
use loom_vcs_core::wc::disk::ignores::{Caches, IgnoreRules};
use loom_vcs_core::wc::disk::{DiskBackend, Settings, Time};

use super::disk::Disk;

/// Real directories in a scratch folder. Its clocks, the machine's and the one that stamps stat records, stand far past
/// every file's timestamps, so no read is racy unless a test sets a clock itself.
#[derive(Clone)]
pub struct Directory {
    scratch: Rc<tempfile::TempDir>,
    /// A second backend over the same folders: another process looking for generations.
    finder: Rc<DiskBackend>,
    ignored: Rc<RefCell<Vec<String>>>,
    cached: Rc<RefCell<Vec<String>>>,
    /// Where each generation another process moved away now is.
    moved: Rc<RefCell<Vec<(Binding, PathBuf)>>>,
    /// Files made unreadable: loom cannot open them, but the test still reads them as their owner would.
    unreadable: Rc<RefCell<Vec<(Binding, String)>>>,
    /// What each holder keeps open, until it lets go or the test ends.
    held: Rc<RefCell<Vec<(Binding, Holder)>>>,
}

/// 2100-01-01.
const FAR_FUTURE: Time = Time { sec: 4_102_444_800, nsec: 0 };

impl Directory {
    fn settings(scratch: &Path) -> Settings {
        let mut settings = Settings::new(scratch.join("copies"), scratch.join("areas"));
        settings.now = Arc::new(|| FAR_FUTURE.nanos());
        settings.stamp = Arc::new(|_| Ok(FAR_FUTURE));
        settings
    }

    fn name(place: &Binding) -> PathBuf {
        DiskBackend::path_of(place).unwrap()
    }

    /// Where a generation is now: at its copy's name, in its area, or wherever a test moved it.
    pub fn generation(&self, generation: &Binding) -> PathBuf {
        self.find(generation).expect("the generation is at a name, in its area or where a test moved it")
    }

    /// Where a generation is now, if anywhere: a prune that freed it left it nowhere.
    fn find(&self, generation: &Binding) -> Option<PathBuf> {
        if let Some((_, path)) = self.moved.borrow().iter().find(|(moved, _)| moved == generation) {
            return Some(path.clone());
        }
        self.finder.find_generation(generation).unwrap()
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
        let file = self.find(generation)?.join(path);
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
    type Backend = DiskBackend;
    const MEASURE: Measure = Measure::Allocated;
    const SEES_EVERY_PROCESS: bool = false;

    fn make() -> (DiskBackend, Directory) {
        let scratch = tempfile::tempdir().unwrap();
        for dir in ["copies", "areas"] {
            std::fs::create_dir(scratch.path().join(dir)).unwrap();
        }
        let backend = DiskBackend::new(Self::settings(scratch.path()));
        let finder = Rc::new(DiskBackend::new(Self::settings(scratch.path())));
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

    fn ignore(&self, backend: &mut DiskBackend, prefix: &str) {
        self.ignored.borrow_mut().push(prefix.trim_end_matches('/').to_string());
        backend.settings_mut().ignores = Arc::new(Prefixes(self.ignored.borrow().clone()));
    }

    fn cache(&self, backend: &mut DiskBackend, prefix: &str) {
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
        let slot = DiskBackend::slot_path(place, generation)?;
        if std::fs::symlink_metadata(&slot).is_err() {
            Self::make_entry(&slot, files);
        }
        Ok(())
    }

    fn plant_prune(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let prune = DiskBackend::prune_path(place)?;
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

    fn put_in_slot(&self, place: &Binding, slot: GenId, generation: &Binding) -> Result<()> {
        let from = self.generation(generation);
        let to = DiskBackend::slot_path(place, slot)?;
        if !to.exists() {
            std::fs::rename(&from, &to).unwrap();
            self.moved.borrow_mut().retain(|(moved, _)| moved != generation);
        }
        Ok(())
    }

    fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()> {
        let file = self.generation(generation).join(path);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        self.unreadable.borrow_mut().push((generation.clone(), path.to_string()));
        Ok(())
    }

    fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let slot = DiskBackend::slot_path(place, generation)?;
        self.take_away(&slot);
        Self::make_entry(&slot, files);
        Ok(())
    }

    /// Another process holds the generation: works in it, keeps it open, or maps one of its files shared with the
    /// descriptor closed.
    fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()> {
        let root = self.generation(generation);
        let holder = match how {
            HeldBy::Mapping => {
                let file = std::fs::read_dir(&root)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.is_file())
                    .expect("a file to map");
                Holder::start("map", &file, &[])
            }
            HeldBy::CurrentDirectory => Holder::start("cwd", &root, &[]),
            HeldBy::Descriptor | HeldBy::Mount => Holder::start("descriptor", &root, &[]),
        };
        self.held.borrow_mut().push((generation.clone(), holder));
        Ok(())
    }

    fn release(&self, generation: &Binding) -> Result<()> {
        self.held.borrow_mut().retain(|(held, _)| held != generation);
        Ok(())
    }
}

/// A shared, writable mapping of a file's first bytes, made in this process as a program that embeds loom makes one.
pub struct SharedMapping {
    at: *mut libc::c_void,
    len: usize,
}

impl SharedMapping {
    pub fn of(file: &std::fs::File, len: usize) -> SharedMapping {
        use std::os::fd::AsRawFd as _;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a fresh mapping of an open file, which nothing else in this process maps.
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        assert_ne!(at, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
        SharedMapping { at, len }
    }

    /// Writes `bytes` at the start of the file through the mapping.
    pub fn write(&self, bytes: &[u8]) {
        assert!(bytes.len() <= self.len);
        // SAFETY: the mapping is writable and at least `bytes.len()` long.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.at.cast::<u8>(), bytes.len()) };
    }
}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        // SAFETY: the mapping this value made, unmapped once.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// Another process holding a path, as the lane child's `hold` does, until dropped.
pub struct Holder(std::process::Child);

impl Holder {
    /// Starts the process and waits until it holds `path` by `how`: `cwd`, `descriptor`, `map`, `write`, which writes
    /// `bytes` through a writable mapping, or `hidden`, which does so from a process the kernel shows no other.
    pub fn start(how: &str, path: &Path, bytes: &[&str]) -> Holder {
        use std::io::BufRead as _;
        let Some(program) = option_env!("CARGO_BIN_EXE_loom-vcs-lane-child") else {
            panic!("the lane child is built only with the test-fault feature")
        };
        let mut child = std::process::Command::new(program)
            .arg("hold")
            .arg(how)
            .arg(path)
            .args(bytes)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut said).unwrap();
        assert_eq!(said, "held\n", "the child could not hold {path:?} by {how}");
        Holder(child)
    }

    #[cfg(target_os = "linux")]
    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Has the process write `bytes` at the start of the file through its writable mapping, and waits until it has.
    #[cfg(target_os = "linux")]
    pub fn write(&mut self, bytes: &str) {
        use std::io::{BufRead as _, Write as _};
        let input = self.0.stdin.as_mut().unwrap();
        writeln!(input, "{bytes}").unwrap();
        input.flush().unwrap();
        let mut said = String::new();
        std::io::BufReader::new(self.0.stdout.as_mut().unwrap()).read_line(&mut said).unwrap();
        assert_eq!(said, "wrote\n", "the child could not write {bytes:?}");
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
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
