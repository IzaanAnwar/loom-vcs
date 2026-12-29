//! Generations as whole directory trees, published by one atomic exchange of names.
//!
//! A copy's name is a directory in the copies' folder. Its generations are built in its private area on the same
//! volume, under `slots/<generation>`, and published with `RENAME_SWAP` (macOS) or `RENAME_EXCHANGE` (Linux). A new
//! copy appears by a rename that never replaces, and an archive leaves its name the same way. Loom never writes inside
//! a generation that has been at the name, except when a prune removes what it saved, and then only what it saved.
//!
//! Every path loom touches is a name inside a directory it holds open, reached without following a link, so a writer
//! that swaps a directory for a link cannot send loom outside the tree it means. A generation is known by its
//! identity (its area's random id, its inode number and its birth time), never by where it is.
//!
//! - `sys`: the handle-relative system calls; `identity`, `binding`: what names a generation and a place.
//! - `area`: the private area, its build log and its locks; `settled`: what the last sweep judged.
//! - `walk`, `read`, `capture`: reading a generation into trees; `stats`: what the last read saw, so the next reads
//!   only what changed; `watch`: which retired generations a save reads; `build`: making one.
//! - `prune`: saving a retired generation and removing only what was saved; `holders`: the processes seen holding one;
//!   `freeing`: freeing what a prune set aside; `locality`: what a volume's freeing may rest on.
//! - `probe`: what the volume can do, tried once; `points`: where inside a step a crash test stops or acts.

mod area;
mod backend;
mod binding;
mod build;
mod capture;
mod freeing;
mod holders;
mod identity;
pub mod ignores;
mod locality;
pub mod points;
mod probe;
mod prune;
mod read;
mod settled;
mod stats;
mod sys;
mod walk;
mod watch;

use std::collections::{HashMap, HashSet};
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use self::area::Area;
use self::binding::Place;
use self::identity::{AreaId, Identity};
use self::ignores::{Caches, IgnoreRules};
pub use self::probe::Probe;
pub use self::prune::PRUNE_GRANULE;
#[cfg(feature = "test-fault")]
pub use self::read::counting_reads;
use self::sys::Dir;
pub use self::sys::{Fence, Time};
use crate::lanes::decide::locality::VolumeFacts;
use crate::lanes::ids::GenId;
use crate::lanes::lane::Binding;
use crate::{Error, Result};

/// Where copies live, and how they are read.
#[derive(Clone)]
pub struct Settings {
    /// The folder that holds the copies' names.
    pub copies: PathBuf,
    /// The folder that holds each copy's private area. It must be on the copies' volume: a publish is a rename
    /// between the two, and no rename crosses volumes.
    pub areas: PathBuf,
    /// The ignore rules in force at a copy's root, before its own ignore files.
    pub ignores: Arc<dyn IgnoreRules>,
    pub caches: Caches,
    /// Nanoseconds since the Unix epoch on the machine's clock: when a prune's read starts, against which a file
    /// written too recently to tell apart is left for the next run.
    pub now: Arc<dyn Fn() -> i128 + Send + Sync>,
    /// Stamps a stat record's own file with the volume's time and returns it: the time the record compares each
    /// file's stamps with.
    pub stamp: Stamp,
    /// Whether the volume holding an area grants write leases as freeing needs them, tried once per volume in its
    /// set-aside folder.
    pub leases: Leases,
    /// What a copy's volume is: its file system, whether it is local and whether this machine exports it, read from
    /// the set-aside folder's descriptor at the start of every prune.
    pub volume: Volume,
}

/// See `Settings::stamp`.
pub type Stamp = Arc<dyn Fn(&std::fs::File) -> std::io::Result<Time> + Send + Sync>;

/// See `Settings::leases`. Given the set-aside folder's path.
pub type Leases = Arc<dyn Fn(&std::path::Path) -> Result<bool> + Send + Sync>;

/// See `Settings::volume`. Given the set-aside folder's descriptor and path.
pub type Volume = Arc<dyn Fn(BorrowedFd<'_>, &std::path::Path) -> Result<VolumeFacts> + Send + Sync>;

impl Settings {
    /// The settings for copies in `copies` with their areas in `areas`, nothing ignored, this machine's clock and the
    /// volume's.
    pub fn new(copies: PathBuf, areas: PathBuf) -> Self {
        let now = || {
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            i128::try_from(since.as_nanos()).unwrap_or(i128::MAX)
        };
        Self {
            copies,
            areas,
            ignores: Arc::new(ignores::NoIgnores),
            caches: Caches::default(),
            now: Arc::new(now),
            stamp: Arc::new(stats::volume_time),
            leases: Arc::new(freeing::grants_leases),
            volume: Arc::new(locality::volume),
        }
    }
}

/// The directory backend. One per process and store.
pub struct DiskBackend {
    settings: Settings,
    /// Each copy this process has opened, by its area's id, so a generation's identity leads to its copy.
    copies: HashMap<AreaId, Rc<Copy>>,
    /// What the operation's look saw.
    look: Look,
    /// Whether each volume grants write leases, by mount id, once tried.
    leases: HashMap<u64, bool>,
}

/// The operation's look at the processes: the scan while it runs, then what it saw. That is the retired generations
/// held, and the files writable under each generation it looked at, by that generation's identity, since a
/// generation's path changes when an exchange retires it. Each generation's files are kept for its next capture only.
#[derive(Default)]
struct Look {
    running: Option<Running>,
    held: HashSet<GenId>,
    writable: HashMap<Identity, HashSet<String>>,
}

/// A scan of the processes on its own thread, and the generations it looks under.
struct Running {
    scan: std::thread::JoinHandle<holders::Scan>,
    copy: Rc<Copy>,
    under: Vec<Under>,
}

/// A generation a look scans under: the live one at the copy's name, or a retired one in the area.
struct Under {
    identity: Identity,
    retired: Option<GenId>,
    path: PathBuf,
}

impl DiskBackend {
    pub fn new(settings: Settings) -> Self {
        Self { settings, copies: HashMap::new(), look: Look::default(), leases: HashMap::new() }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Settings changed here apply to every read and build from then on.
    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    /// The path of a copy's name: where a person or a tool reads and writes it.
    pub fn path_of(place: &Binding) -> Result<PathBuf> {
        let place = Place::of(place)?;
        Ok(place.parent.join(&place.name))
    }

    /// The path of a copy's slot for `generation`, whatever is there.
    pub fn slot_path(place: &Binding, generation: GenId) -> Result<PathBuf> {
        let place = Place::of(place)?;
        let slots = place.area.join(area::SLOTS.to_string_lossy().as_ref());
        Ok(slots.join(area::name_of(generation).to_string_lossy().as_ref()))
    }

    /// The path of a copy's prune area, where generations wait to be freed.
    pub fn prune_path(place: &Binding) -> Result<PathBuf> {
        Ok(Place::of(place)?.area.join(area::PRUNE.to_string_lossy().as_ref()))
    }

    /// The path of a copy's set-aside area, where pruned files wait for a later run to free them.
    pub fn freeing_path(place: &Binding) -> Result<PathBuf> {
        Ok(Place::of(place)?.area.join(area::FREEING.to_string_lossy().as_ref()))
    }

    /// Where a generation is now: at a copy's name, or in its copy's area. `None` once it is in neither.
    pub fn find_generation(&self, generation: &Binding) -> Result<Option<PathBuf>> {
        let identity = binding::identity_of(generation)?;
        let copies = Dir::open(&self.settings.copies)?;
        for name in copies.names().map_err(Error::io(self.settings.copies.display()))? {
            if Identity::of(identity.area, &copies, &name)? == Some(identity) {
                return Ok(Some(self.settings.copies.join(name.to_string_lossy().as_ref())));
            }
        }
        let areas = std::fs::read_dir(&self.settings.areas).map_err(Error::io(self.settings.areas.display()))?;
        for entry in areas {
            let path = entry.map_err(Error::io(self.settings.areas.display()))?.path();
            let area = match Area::open(&path) {
                Ok(Some(area)) => area,
                Ok(None) | Err(Error::Refused(_)) => continue,
                Err(e) => return Err(e),
            };
            if area.id == identity.area {
                return Ok(area.path_of(&identity, None)?.map(|at| area.path.join(at)));
            }
        }
        Ok(None)
    }

    /// Opens a copy's area, making it if needed, and the directory holding its name, once per process.
    fn copy(&mut self, place: &Binding) -> Result<Rc<Copy>> {
        let wanted = Place::of(place)?;
        if let Some(copy) = self.copies.values().find(|c| c.place == wanted) {
            return Ok(copy.clone());
        }
        let area = Area::open_or_make(&wanted.area)?;
        let parent = Dir::open(&wanted.parent)?;
        let same_mount = parent.stat().map_err(Error::io(wanted.parent.display()))?.mount
            == area.dir.stat().map_err(Error::io(wanted.area.display()))?.mount;
        if !same_mount {
            return Err(Error::Refused(format!(
                "{} and {} are on different mounts: a publish is a rename between them",
                wanted.parent.display(),
                wanted.area.display()
            )));
        }
        let name = sys::cstring(wanted.name.as_bytes())?;
        let copy = Rc::new(Copy { place: wanted, area, parent, name });
        self.copies.insert(copy.area.id, copy.clone());
        Ok(copy)
    }

    /// The copy a generation belongs to: one this process opened, as every operation opens its copy first.
    /// A copy this process opened before, by its place.
    fn opened(&self, place: &Binding) -> Result<Rc<Copy>> {
        let wanted = Place::of(place)?;
        self.copies
            .values()
            .find(|copy| copy.place == wanted)
            .cloned()
            .ok_or_else(|| Error::NotFound("a copy this process has not opened".into()))
    }

    fn copy_of(&self, identity: &Identity) -> Result<Rc<Copy>> {
        self.copies
            .get(&identity.area)
            .cloned()
            .ok_or_else(|| Error::NotFound("a generation of a copy this process has not opened".into()))
    }

    /// The generation's directory, opened wherever it is now and checked to be it.
    fn open_generation(&self, generation: &Binding) -> Result<Option<(Rc<Copy>, Dir)>> {
        let identity = binding::identity_of(generation)?;
        let copy = self.copy_of(&identity)?;
        let Some((dir, name)) = copy.find(&identity)? else { return Ok(None) };
        let opened = match dir.open_at(&name) {
            Ok(opened) => opened,
            Err(e) if sys::is_missing(&e) || sys::is_link_or_not_dir(&e) => return Ok(None),
            Err(e) => return Err(Error::io(format!("open {name:?}"))(e)),
        };
        let stat = opened.stat().map_err(Error::io("stat a generation"))?;
        if stat.ino != identity.ino {
            return Ok(None);
        }
        Ok(Some((copy, opened)))
    }
}

/// A copy this process has opened: its place, its area, and the directory holding its name.
pub(crate) struct Copy {
    place: Place,
    area: Area,
    parent: Dir,
    name: std::ffi::CString,
}

impl Copy {
    fn slot(&self, generation: GenId) -> (&Dir, std::ffi::CString) {
        (&self.area.slots, area::name_of(generation))
    }

    fn at_name(&self) -> (&Dir, std::ffi::CString) {
        (&self.parent, self.name.clone())
    }

    /// The directory and name of where a foreign entry was found: the copy's name, or a path in the area.
    fn place_of(&self, at: &str) -> Result<(&Dir, std::ffi::CString)> {
        if at == binding::AT_NAME {
            return Ok(self.at_name());
        }
        self.area.at(at)
    }

    /// The identity of what is at a place, if anything.
    fn identity_at(&self, (dir, name): (&Dir, std::ffi::CString)) -> Result<Option<Identity>> {
        Identity::of(self.area.id, dir, &name)
    }

    /// Where the entry with `identity` is, as a path a process would use.
    fn path_of(&self, identity: &Identity) -> Result<Option<PathBuf>> {
        if self.identity_at(self.at_name())? == Some(*identity) {
            return Ok(Some(self.place.parent.join(&self.place.name)));
        }
        Ok(self.area.path_of(identity, None)?.map(|at| self.area.path.join(at)))
    }

    /// Where the entry with `identity` is: the copy's name, a slot, or the prune area.
    fn find(&self, identity: &Identity) -> Result<Option<(&Dir, std::ffi::CString)>> {
        if self.identity_at(self.at_name())? == Some(*identity) {
            return Ok(Some(self.at_name()));
        }
        let Some(at) = self.area.path_of(identity, None)? else { return Ok(None) };
        let (dir, name) = self.area.at(&at)?;
        Ok(Some((dir, name)))
    }
}
