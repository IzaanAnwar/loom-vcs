//! A copy's private area: `slots/<generation>` for its generations, `prune/` for those a prune has moved out of their
//! slots, `freeing/` for the files a prune set aside and `freeing.log` for what was saved of each, `stats/` for each
//! generation's stat record, the build log, the two locks and the sweep's record.
//!
//! An area is made whole under a temporary name and renamed into place, so it never exists without its id. The build
//! log gets a generation's number, flushed, before its slot is made, and the slot's identity after: a slot whose
//! number is not logged with its identity is never taken for loom's, because loom cannot show it made it. The log is
//! only appended to: a build loom forgets gets a line of its own that strikes it.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::binding::Entry;
use super::identity::{AreaId, Identity};
use super::stats::Records;
use super::sys::{self, Dir};
use super::watch::Watches;
use crate::lanes::backend::{AreaItem, CopyLock};
use crate::lanes::decide::area::{AreaEntry, Logged};
use crate::lanes::ids::{GenId, hex};
use crate::{Error, Result};

pub const SLOTS: &CStr = c"slots";
pub const PRUNE: &CStr = c"prune";
const STATS: &CStr = c"stats";
pub const FREEING: &CStr = c"freeing";
pub const FREEING_LOG: &CStr = c"freeing.log";
pub const FREEING_LOG_NEXT: &CStr = c"freeing.log.next";
const ID_FILE: &CStr = c"id";
const LOCK: &CStr = c"lock";
const PRUNE_LOCK: &CStr = c"prune.lock";
const LOG: &CStr = c"builds.log";
/// Marks a build log line that strikes the build it names.
const STRUCK: char = '-';
pub const SETTLED: &CStr = c"settled";
pub const SETTLED_NEXT: &CStr = c"settled.next";
/// The waits, in milliseconds, before each try at a lock: about a tenth of a second in all, far longer than a child takes to start its
/// program, and short enough that a lock another process really holds is reported at once.
const LOCK_WAITS_MS: [u64; 8] = [0, 1, 2, 4, 8, 16, 32, 64];
/// Loom's own entries at the top of an area.
const OWN: [&CStr; 12] = [
    ID_FILE,
    LOCK,
    PRUNE_LOCK,
    LOG,
    SETTLED,
    SETTLED_NEXT,
    SLOTS,
    PRUNE,
    STATS,
    FREEING,
    FREEING_LOG,
    FREEING_LOG_NEXT,
];

pub struct Area {
    pub id: AreaId,
    pub path: PathBuf,
    pub dir: Dir,
    pub slots: Dir,
    pub prune: Dir,
    pub stats: Dir,
    /// Outside every generation, so no process working in one reaches a file set aside by a relative path.
    pub freeing: Dir,
    /// This open made the set-aside directory again, so what the record names in it was lost with the old one.
    pub freeing_made: bool,
}

/// A lock on an area: an exclusive `flock` on one of its lock files, released when its descriptor closes, including
/// when its process dies.
pub struct AreaLock {
    _file: std::fs::File,
}

impl CopyLock for AreaLock {}

impl Area {
    /// Opens the area at `path`, making it if it is not there.
    pub fn open_or_make(path: &Path) -> Result<Area> {
        if let Some(area) = Area::open(path)? {
            return Ok(area);
        }
        let (root, name) = split(path)?;
        let root_dir = Dir::open(root)?;
        if root_dir.birth_at(c".").map_err(Error::io(root.display()))?.is_none() {
            return Err(Error::Refused(format!(
                "the volume holding {} records no birth times, and a copy's generations are known by theirs",
                root.display()
            )));
        }
        let probe = super::probe::probe_in(&root_dir)?;
        let lacking =
            [(probe.exchange, "exchange two names in one step"), (probe.exclusive_rename, "rename without replacing")];
        if let Some((_, what)) = lacking.iter().find(|(has, _)| !has) {
            return Err(Error::Refused(format!(
                "the volume holding {} cannot {what}, and publishing a generation needs it",
                root.display()
            )));
        }
        let temp = sys::cstring(format!(".new-{}", random_hex()?).as_bytes())?;
        make_whole(&root_dir, &temp)?;
        match root_dir.rename_no_replace(&temp, &root_dir, &name) {
            Ok(()) => root_dir.sync().map_err(Error::io(root.display()))?,
            // Another process made it first: its area stands, and the unused one stays beside it, never removed.
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
            Err(e) => return Err(Error::io(path.display())(e)),
        }
        Area::open(path)?.ok_or_else(|| Error::NotFound(format!("the area {} vanished", path.display())))
    }

    /// Opens the area at `path`; `None` when there is none.
    pub fn open(path: &Path) -> Result<Option<Area>> {
        let dir = match Dir::open(path) {
            Ok(dir) => dir,
            Err(Error::Io { source, .. }) if sys::is_missing(&source) => return Ok(None),
            Err(e) => return Err(e),
        };
        let id = read_id(&dir).map_err(|e| Error::Refused(format!("{} is not a loom area: {e}", path.display())))?;
        let at = |name: &CStr| Error::io(format!("{}/{name:?}", path.display()));
        let sub = |name: &CStr| dir.open_at(name).map_err(at(name));
        // A lost stats directory is made again empty, which watches every generation, and a lost freeing directory
        // is made again empty: what was in it is gone with it. `mkdir_at` reads a directory another open made first
        // as made by that open.
        let made = |name: &CStr| -> std::io::Result<(Dir, bool)> {
            match dir.open_at(name) {
                Err(e) if sys::is_missing(&e) => {
                    let made = dir.mkdir_at(name, 0o700)?;
                    Ok((dir.open_at(name)?, made))
                }
                opened => opened.map(|opened| (opened, false)),
            }
        };
        let (stats, _) = made(STATS).map_err(at(STATS))?;
        let (freeing, freeing_made) = made(FREEING).map_err(at(FREEING))?;
        let (slots, prune) = (sub(SLOTS)?, sub(PRUNE)?);
        Ok(Some(Area { id, path: path.to_path_buf(), dir, slots, prune, stats, freeing, freeing_made }))
    }

    /// Whether the prune area is the one this area was opened with, still owned by this user, open to no one else, and
    /// on the slots' mount: a generation moved into it is then out of every other user's reach, and its removal never
    /// crosses a mount.
    pub fn prune_area_is_safe(&self) -> Result<bool> {
        let io = |e| Error::io(format!("{}/prune", self.path.display()))(e);
        let held = self.prune.stat().map_err(io)?;
        let named = self.dir.stat_at(PRUNE).map_err(io)?;
        let slots = self.slots.stat().map_err(io)?;
        let owner = self.prune.owner().map_err(io)?;
        Ok(named.is_some_and(|n| (n.ino, n.mount) == (held.ino, held.mount))
            && owner == unsafe { libc::getuid() }
            && held.mode & 0o777 == 0o700
            && held.mount == slots.mount)
    }

    /// Whether the stats directory this area was opened with is still the one at its name.
    pub fn stats_in_place(&self) -> Result<bool> {
        let io = |e| Error::io(format!("{}/stats", self.path.display()))(e);
        let held = self.stats.stat().map_err(io)?;
        let named = self.dir.stat_at(STATS).map_err(io)?;
        Ok(named.is_some_and(|n| (n.ino, n.mount) == (held.ino, held.mount)))
    }

    /// The stat records of the copy's generations.
    pub fn records(&self) -> Records<'_> {
        Records { dir: &self.stats, boot: sys::boot_id() }
    }

    /// Which of the copy's generations a save reads.
    pub fn watches(&self) -> Watches<'_> {
        Watches { dir: &self.stats }
    }

    /// Removes what the area keeps about a generation, once the generation is gone.
    pub fn forget(&self, generation: GenId) -> Result<()> {
        let io = |e| Error::io(format!("forget generation {generation}"))(e);
        self.records().remove(generation).map_err(io)?;
        self.watches().forget(generation).map_err(io)
    }

    /// The copy lock, or `Unavailable` at once if another process holds it.
    pub fn lock(&self) -> Result<AreaLock> {
        self.take(LOCK, "the copy")
    }

    /// The prune lock, held by one prune or close of the copy at a time.
    pub fn lock_prune(&self) -> Result<AreaLock> {
        self.take(PRUNE_LOCK, "a prune of the copy")
    }

    /// Takes a lock, waiting a little for one held only for an instant: a lock goes with the last descriptor of the
    /// open file, and a child that another thread of this process is starting holds a copy of each descriptor until
    /// it runs its program, so a lock this process just let go of can still be held for that long.
    fn take(&self, name: &CStr, what: &str) -> Result<AreaLock> {
        for wait in LOCK_WAITS_MS {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            if let Some(file) = sys::try_lock(&self.dir, name).map_err(Error::io(format!("lock {what}")))? {
                return Ok(AreaLock { _file: file });
            }
        }
        Err(Error::Unavailable(format!("another process holds {what} at {}", self.path.display())))
    }

    /// Appends a generation's number, or its number and the identity its slot was made with, and flushes the log.
    pub fn log(&self, generation: GenId, identity: Option<&Identity>) -> Result<()> {
        let mut line = generation.to_string();
        if let Some(identity) = identity {
            let mut bytes = vec![];
            identity.encode(&mut bytes);
            line.push(' ');
            line.push_str(&hex(&bytes));
        }
        line.push('\n');
        let mut file = self.dir.append_at(LOG, 0o600).map_err(Error::io("open the build log"))?;
        file.write_all(line.as_bytes()).and_then(|()| file.sync_all()).map_err(Error::io("write the build log"))
    }

    /// Appends that the build of `generation` with `identity` is no longer loom's, and flushes the log: from then on
    /// the number reads as never logged, so an entry with that identity is foreign wherever it turns up.
    pub fn strike(&self, generation: GenId, identity: &Identity) -> Result<()> {
        let mut bytes = vec![];
        identity.encode(&mut bytes);
        let line = format!("{generation} {STRUCK}{}\n", hex(&bytes));
        let mut file = self.dir.append_at(LOG, 0o600).map_err(Error::io("open the build log"))?;
        file.write_all(line.as_bytes()).and_then(|()| file.sync_all()).map_err(Error::io("write the build log"))
    }

    /// The build log: each logged number, with the identity its slot was made with if that was logged too, and none
    /// that a later line struck. A torn line is skipped, which only ever makes an entry foreign, or keeps a struck
    /// build loom's until the prune that struck it runs again.
    pub fn build_log(&self) -> Result<BTreeMap<GenId, Option<Identity>>> {
        let mut text = String::new();
        match self.dir.open_file_at(LOG) {
            Ok(mut file) => file.read_to_string(&mut text).map_err(Error::io("read the build log"))?,
            Err(e) if sys::is_missing(&e) => 0,
            Err(e) => return Err(Error::io("open the build log")(e)),
        };
        let mut log = BTreeMap::new();
        for line in text.lines() {
            let mut parts = line.split(' ');
            let Some(Ok(number)) = parts.next().map(str::parse::<u64>) else { continue };
            let field = parts.next();
            if let Some(struck) = field.and_then(|f| f.strip_prefix(STRUCK)) {
                let struck = unhex(struck).and_then(|b| Identity::decode(&b).ok());
                if struck.is_some() && log.get(&GenId(number)) == Some(&struck) {
                    log.remove(&GenId(number));
                }
                continue;
            }
            let identity = field.and_then(unhex).and_then(|b| Identity::decode(&b).ok());
            let known = log.entry(GenId(number)).or_insert(None);
            if identity.is_some() {
                *known = identity;
            }
        }
        Ok(log)
    }

    /// Every entry of the area, with what the build log says of each slot. A generation loom built is bound as one
    /// wherever it is; anything else is bound with the path it was found at.
    pub fn items(&self) -> Result<Vec<AreaItem>> {
        let log = self.build_log()?;
        let built: HashSet<Identity> = log.values().flatten().copied().collect();
        let mut items = vec![];
        for name in self.dir.names().map_err(Error::io(self.path.display()))? {
            if !OWN.contains(&name.as_c_str()) && !name.to_bytes().starts_with(b".new-") {
                self.push(&mut items, &self.dir, &name, "", |_| AreaEntry::Unknown)?;
            }
        }
        for name in self.slots.names().map_err(Error::io(self.path.display()))? {
            self.push(&mut items, &self.slots, &name, "slots/", |identity| match generation_named(&name) {
                None => AreaEntry::Unknown,
                Some(generation) => {
                    let logged = match log.get(&generation) {
                        Some(Some(made)) if *made == identity => Logged::SameIdentity,
                        Some(_) => Logged::OtherIdentity,
                        None => Logged::No,
                    };
                    AreaEntry::Slot { generation, logged }
                }
            })?;
        }
        for name in self.prune.names().map_err(Error::io(self.path.display()))? {
            self.push(&mut items, &self.prune, &name, "prune/", |_| AreaEntry::Prune)?;
        }
        for item in &mut items {
            if let Entry::Foreign { identity, .. } = Entry::of(&item.binding)?
                && built.contains(&identity)
                && matches!(item.entry, AreaEntry::Slot { logged: Logged::SameIdentity, .. } | AreaEntry::Prune)
            {
                item.binding = Entry::Generation(identity).binding();
            }
        }
        Ok(items)
    }

    /// Adds the entry `name` of `dir`, judged by `judge` from its identity; an entry gone meanwhile is skipped.
    fn push(
        &self,
        items: &mut Vec<AreaItem>,
        dir: &Dir,
        name: &CStr,
        prefix: &str,
        judge: impl FnOnce(Identity) -> AreaEntry,
    ) -> Result<()> {
        if let Some(identity) = Identity::of(self.id, dir, name)? {
            let at = format!("{prefix}{}", name.to_string_lossy());
            items.push(AreaItem { entry: judge(identity), binding: Entry::Foreign { identity, at }.binding() });
        }
        Ok(())
    }

    /// Where an entry with `identity` is in the area, as a path the area's items use: its slot, or its name in the
    /// prune area. `None` when it is in neither.
    pub fn path_of(&self, identity: &Identity, slot: Option<GenId>) -> Result<Option<String>> {
        if let Some(slot) = slot
            && Identity::of(self.id, &self.slots, &name_of(slot))? == Some(*identity)
        {
            return Ok(Some(format!("slots/{slot}")));
        }
        for (dir, prefix) in [(&self.slots, "slots/"), (&self.prune, "prune/")] {
            for name in dir.names().map_err(Error::io(self.path.display()))? {
                if Identity::of(self.id, dir, &name)? == Some(*identity) {
                    return Ok(Some(format!("{prefix}{}", name.to_string_lossy())));
                }
            }
        }
        Ok(None)
    }

    /// The directory and name of a path the area's items use.
    pub fn at(&self, at: &str) -> Result<(&Dir, CString)> {
        let (dir, name) = match at.split_once('/') {
            Some(("slots", name)) => (&self.slots, name),
            Some(("prune", name)) => (&self.prune, name),
            None => (&self.dir, at),
            Some(_) => return Err(Error::Refused(format!("{at:?} is not a path of an area"))),
        };
        Ok((dir, sys::cstring(name.as_bytes())?))
    }
}

/// The name of generation `generation`'s slot.
pub fn name_of(generation: GenId) -> CString {
    CString::new(generation.to_string()).expect("digits hold no NUL")
}

/// A fresh name nothing else has: 128 random bits.
pub fn random_hex() -> Result<String> {
    let mut random = [0u8; 16];
    sys::random(&mut random)?;
    Ok(hex(&random))
}

/// Makes a whole area under `temp`: its subdirectories and its id file, flushed.
fn make_whole(root: &Dir, temp: &CStr) -> Result<()> {
    let io = |e| Error::io("make an area")(e);
    root.mkdir_at(temp, 0o700).map_err(io)?;
    let dir = root.open_at(temp).map_err(io)?;
    for sub in [SLOTS, PRUNE, STATS, FREEING] {
        dir.mkdir_at(sub, 0o700).map_err(io)?;
    }
    let id = random_hex()?;
    let file = dir.create_file_at(ID_FILE, format!("{id}\n").as_bytes(), 0o600).map_err(io)?;
    file.sync_all().map_err(io)?;
    dir.sync().map_err(io)?;
    root.sync().map_err(io)
}

fn read_id(dir: &Dir) -> std::result::Result<AreaId, String> {
    let mut text = String::new();
    let mut file = dir.open_file_at(ID_FILE).map_err(|e| e.to_string())?;
    file.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let bytes = unhex(text.trim()).ok_or("its id is not hex")?;
    Ok(AreaId(bytes.try_into().map_err(|_| "its id is not 16 bytes")?))
}

fn split(path: &Path) -> Result<(&Path, CString)> {
    let refused = || Error::Refused(format!("{} has no parent directory", path.display()));
    let root = path.parent().ok_or_else(refused)?;
    let name = path.file_name().ok_or_else(refused)?;
    Ok((root, sys::cstring(name.as_encoded_bytes())?))
}

/// The generation a slot is named for: its name is the number in plain decimal, nothing else.
fn generation_named(name: &CStr) -> Option<GenId> {
    let text = name.to_str().ok()?;
    let number = text.parse::<u64>().ok()?;
    (number.to_string() == text).then_some(GenId(number))
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// procfs records no birth time, so an area is refused there before anything is made.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_area_is_refused_on_a_volume_without_birth_times() {
        let err = Area::open_or_make(Path::new("/proc/loom-area")).err().expect("refused");
        assert!(matches!(&err, Error::Refused(why) if why.contains("no birth times")), "{err:?}");
    }

    /// A volume that cannot exchange two names cannot publish, so no area is made on it, and the refusal says why.
    #[test]
    fn an_area_is_refused_on_a_volume_that_cannot_exchange_two_names() {
        let scratch = tempfile::tempdir().unwrap();
        let err = sys::without_exchange(|| Area::open_or_make(&scratch.path().join("area"))).err().expect("refused");
        assert!(matches!(&err, Error::Refused(why) if why.contains("cannot exchange two names")), "{err:?}");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0, "nothing made");
    }

    #[test]
    fn a_struck_build_reads_as_never_logged_and_only_for_the_identity_it_names() {
        let scratch = tempfile::tempdir().unwrap();
        let area = Area::open_or_make(&scratch.path().join("area")).unwrap();
        let made = |ino| Identity { area: area.id, ino, birth: sys::Time { sec: 1, nsec: 2 } };
        area.log(GenId(3), None).unwrap();
        area.log(GenId(3), Some(&made(30))).unwrap();
        area.log(GenId(4), Some(&made(40))).unwrap();

        area.strike(GenId(3), &made(31)).unwrap();
        assert_eq!(area.build_log().unwrap().get(&GenId(3)), Some(&Some(made(30))), "another identity strikes nothing");
        area.strike(GenId(3), &made(30)).unwrap();
        let log = area.build_log().unwrap();
        assert_eq!(log.get(&GenId(3)), None);
        assert_eq!(log.get(&GenId(4)), Some(&Some(made(40))), "only the build it names");
    }

    #[test]
    fn a_slot_is_named_by_its_plain_decimal_number_only() {
        assert_eq!(generation_named(c"12"), Some(GenId(12)));
        for name in [c"012", c"+12", c"12 ", c"x", c""] {
            assert_eq!(generation_named(name), None, "{name:?}");
        }
    }

    #[test]
    fn a_lock_a_starting_child_still_holds_is_taken_once_the_child_lets_go() {
        let scratch = tempfile::tempdir().unwrap();
        let area = Area::open_or_make(&scratch.path().join("area")).unwrap();
        let lock = area.lock().unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // The child holds a copy of the lock's descriptor, as one between its start and its program does, until the
        // pipe closes.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::close(pipe[1]);
                libc::read(pipe[0], [0u8; 1].as_mut_ptr().cast(), 1);
                libc::_exit(0);
            }
        }
        unsafe { libc::close(pipe[0]) };
        drop(lock);
        assert!(sys::try_lock(&area.dir, LOCK).unwrap().is_none(), "the child still holds it");
        let release = std::thread::spawn(move || unsafe { libc::close(pipe[1]) });
        let taken = area.lock();
        release.join().unwrap();
        unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
        assert!(taken.is_ok(), "{:?}", taken.err());
    }

    #[test]
    fn hex_reads_back_and_odd_or_foreign_text_is_refused() {
        assert_eq!(unhex(&hex(&[0, 1, 0xab, 0xff])), Some(vec![0, 1, 0xab, 0xff]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }
}
