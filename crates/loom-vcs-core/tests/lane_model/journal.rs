//! The model of a copy's save journal against the saves that read and clear it.
//!
//! Two files of one copy are written, each write followed by its hook's append: a whole entry, an entry torn by a
//! crash part way, or, when the lock stays busy past the hook's budget, a mark. A save reads the journal under its
//! lock, captures the files it names (every file when it reads `Unknown`), publishes, and clears what it read. Two
//! saves run at once as the copy's lock lets them: one reads only once the other has published and is left to
//! clear. Any save may be killed between its steps; the journal file or the marks directory may be lost, and a power
//! cut starts a new boot with the journal as it was at any earlier whole state, or with none.
//!
//! Property `nothing hooked is lost`: whenever no save is running, a save that ran now, reading only the journal,
//! would leave every file in the history at least at the version its hook appended. Each weakening removes one
//! guard of the file journal, and the property breaks.
//!
//! The journal's own steps follow `FileJournal`; `replay` runs a path on a real one and compares what each read
//! names.

use std::path::Path;
use std::time::Instant;

use loom_vcs_core::Error;
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::ids::GenId;
use loom_vcs_core::lanes::journal::{FileJournal, Journal as _, Through as RealThrough};
use stateright::{Model, Property};

/// The copy's files, by index.
pub const FILES: usize = 2;
const NAMES: [&str; FILES] = ["a.txt", "b.txt"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weakening {
    None,
    /// An append is skipped when the journal already names its file, as if no save could have read that entry.
    DedupAtAppend,
    /// A clear that finds a torn entry drops it with what the save read, leaving no `Unknown` in its place.
    ClearDropsTear,
    /// A clear drops entries by number alone, whatever journal the save read.
    NoJournalId,
    /// A journal from another boot is trusted, as if a power cut could only leave what was written last.
    NoBootCheck,
    /// A read ignores the marks left by appends past the lock.
    MarksIgnored,
    /// A clear drops every mark, not only those its save read.
    ClearDropsEveryMark,
    /// An append to a journal that is torn, gone or from another boot writes its entry with no `Unknown` first.
    NoUnknownFirst,
    /// A read takes a missing marks directory for one with no marks.
    MarksDirLossIgnored,
    /// Every clear makes the marks directory again, not only that of a save that read it gone and walked.
    AnyClearMakesMarksDir,
    /// A journal found missing is made again, empty, before it is appended to or read.
    RemakeOnMissing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    File(usize),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Header {
    id: u8,
    boot: u8,
    next: u8,
}

/// The journal file. No header: the file is gone, empty or damaged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct JournalFile {
    header: Option<Header>,
    entries: Vec<(u8, Entry)>,
    torn: bool,
}

/// The file as `FileJournal` parses it.
struct Parsed {
    id: Option<u8>,
    next: u8,
    entries: Vec<(u8, Entry)>,
    this_boot: bool,
    torn: bool,
}

impl Parsed {
    fn trusted(&self) -> bool {
        self.this_boot && !self.torn
    }
}

/// What a read names: every file, or some.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Reads {
    unknown: bool,
    files: [bool; FILES],
}

impl Reads {
    fn covers(&self, file: usize) -> bool {
        self.unknown || self.files[file]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Through {
    id: Option<u8>,
    below: u8,
    marks: Vec<u8>,
    marks_lost: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveAt {
    Capture,
    Publish,
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Save {
    at: SaveAt,
    reads: Reads,
    through: Through,
    captured: [Option<u8>; FILES],
}

/// How many saves may run at once.
const AT_ONCE: usize = 2;

/// How many of each thing the outside world may still do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Left {
    pub writes: u8,
    pub tears: u8,
    pub marks: u8,
    pub losses: u8,
    pub marks_dir_losses: u8,
    pub cuts: u8,
    pub kills: u8,
    pub saves: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    /// Each file's version in the copy, in the history, and the last one its hook put in the journal.
    disk: [u8; FILES],
    history: [u8; FILES],
    hooked: [u8; FILES],
    file: JournalFile,
    /// Each whole state the journal file has had, in order, while a power cut may still bring one back.
    past: Vec<JournalFile>,
    marks: Vec<u8>,
    marks_dir: bool,
    boot: u8,
    /// Journals made so far: the next one takes this id.
    made: u8,
    /// Marks left so far: the next one takes this name.
    marked: u8,
    /// The file written whose hook has not appended yet.
    hook: Option<usize>,
    /// The saves running, in the order they read the journal.
    saves: Vec<Save>,
    left: Left,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Write(usize),
    Append,
    TornAppend,
    MarkAppend,
    Loss,
    MarksDirLost,
    /// A power cut that leaves the journal as it was at that earlier whole state, or with none.
    PowerCut(Option<usize>),
    Kill(usize),
    StartSave,
    SaveStep(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct JournalModel {
    pub weakening: Weakening,
    pub left: Left,
}

impl World {
    fn parse(&self, weak: Weakening) -> Parsed {
        match self.file.header {
            None => Parsed { id: None, next: 0, entries: vec![], this_boot: false, torn: true },
            Some(header) => Parsed {
                id: Some(header.id),
                next: self.file.entries.iter().map(|(number, _)| number + 1).fold(header.next, u8::max),
                entries: self.file.entries.clone(),
                this_boot: header.boot == self.boot || weak == Weakening::NoBootCheck,
                torn: self.file.torn,
            },
        }
    }

    /// What a save reading the journal now would read.
    pub fn read(&self, weak: Weakening) -> Reads {
        let parsed = self.parse(weak);
        let marks = !self.marks.is_empty() && weak != Weakening::MarksIgnored;
        let marks_lost = !self.marks_dir && weak != Weakening::MarksDirLossIgnored;
        if marks || marks_lost || !parsed.trusted() {
            return Reads { unknown: true, ..Reads::default() };
        }
        let mut reads = Reads::default();
        for (_, entry) in &parsed.entries {
            match entry {
                Entry::File(file) => reads.files[*file] = true,
                Entry::Unknown => reads.unknown = true,
            }
        }
        reads
    }

    fn fresh_id(&mut self) -> u8 {
        self.made += 1;
        self.made - 1
    }

    fn write_whole(&mut self, id: u8, next: u8, entries: Vec<(u8, Entry)>) {
        self.file = JournalFile { header: Some(Header { id, boot: self.boot, next }), entries, torn: false };
    }

    /// The weakening that makes a journal found missing again, empty and trusted.
    fn remake_if_missing(&mut self, weak: Weakening) {
        if weak == Weakening::RemakeOnMissing && self.file.header.is_none() {
            let id = self.fresh_id();
            self.write_whole(id, 0, vec![]);
        }
    }

    fn append(&mut self, file: usize, weak: Weakening) {
        self.remake_if_missing(weak);
        let parsed = self.parse(weak);
        let number = parsed.next;
        if !parsed.trusted() {
            let id = parsed.id.unwrap_or_else(|| self.fresh_id());
            let mut entries = parsed.entries;
            if weak != Weakening::NoUnknownFirst {
                entries.push((number, Entry::Unknown));
            }
            entries.push((number + 1, Entry::File(file)));
            self.write_whole(id, number + 2, entries);
            return;
        }
        let named =
            parsed.entries.iter().any(|(_, entry)| matches!(entry, Entry::Unknown) || *entry == Entry::File(file));
        if weak == Weakening::DedupAtAppend && named {
            return;
        }
        self.file.entries.push((number, Entry::File(file)));
    }

    fn clear(&mut self, through: &Through, weak: Weakening) {
        if through.marks_lost || weak == Weakening::AnyClearMakesMarksDir {
            self.marks_dir = true;
        }
        let parsed = self.parse(weak);
        let read_this = weak == Weakening::NoJournalId || (parsed.id.is_some() && parsed.id == through.id);
        let count = parsed.entries.len();
        let mut kept: Vec<(u8, Entry)> =
            parsed.entries.into_iter().filter(|(number, _)| !read_this || *number >= through.below).collect();
        if weak == Weakening::ClearDropsEveryMark {
            self.marks.clear();
        }
        self.marks.retain(|mark| !through.marks.contains(mark));
        if kept.len() == count && parsed.this_boot && !parsed.torn {
            return;
        }
        let id = parsed.id.unwrap_or_else(|| self.fresh_id());
        if parsed.torn && weak != Weakening::ClearDropsTear {
            kept.push((parsed.next, Entry::Unknown));
            self.write_whole(id, parsed.next + 1, kept);
            return;
        }
        self.write_whole(id, parsed.next, kept);
    }

    /// The history after a save that runs now, alone, reading only the journal.
    fn saved_now(&self, weak: Weakening) -> [u8; FILES] {
        let reads = self.read(weak);
        let mut history = self.history;
        for (file, version) in history.iter_mut().enumerate() {
            if reads.covers(file) {
                *version = (*version).max(self.disk[file]);
            }
        }
        history
    }

    fn hooked(&mut self) -> Option<usize> {
        let file = self.hook.take()?;
        self.hooked[file] = self.disk[file];
        Some(file)
    }

    /// Keeps the file's state for a power cut to bring back: each whole state once, in the order first seen, and
    /// none once no cut is left.
    fn remember(&mut self) {
        if self.left.cuts == 0 {
            self.past.clear();
        } else if self.file.header.is_some() && !self.file.torn && !self.past.contains(&self.file) {
            self.past.push(self.file.clone());
        }
    }
}

impl Model for JournalModel {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        let file = JournalFile { header: Some(Header { id: 0, boot: 0, next: 0 }), entries: vec![], torn: false };
        vec![World {
            disk: [0; FILES],
            history: [0; FILES],
            hooked: [0; FILES],
            past: vec![file.clone()],
            file,
            marks: vec![],
            marks_dir: true,
            boot: 0,
            made: 1,
            marked: 0,
            hook: None,
            saves: vec![],
            left: self.left,
        }]
    }

    fn actions(&self, w: &World, actions: &mut Vec<Action>) {
        let left = w.left;
        match w.hook {
            None if left.writes > 0 => actions.extend((0..FILES).map(Action::Write)),
            None => {}
            Some(_) => {
                actions.push(Action::Append);
                if left.tears > 0 && w.parse(self.weakening).trusted() {
                    actions.push(Action::TornAppend);
                }
                if left.marks > 0 {
                    actions.push(Action::MarkAppend);
                }
            }
        }
        if left.losses > 0 && w.file.header.is_some() {
            actions.push(Action::Loss);
        }
        if left.marks_dir_losses > 0 && w.marks_dir {
            actions.push(Action::MarksDirLost);
        }
        if left.cuts > 0 {
            actions.push(Action::PowerCut(None));
            actions.extend((0..w.past.len()).map(|state| Action::PowerCut(Some(state))));
        }
        for running in 0..w.saves.len() {
            actions.push(Action::SaveStep(running));
            if left.kills > 0 {
                actions.push(Action::Kill(running));
            }
        }
        // The copy's lock is held from a save's read through its publish.
        let locked = w.saves.iter().any(|save| save.at != SaveAt::Clear);
        if left.saves > 0 && w.saves.len() < AT_ONCE && !locked {
            actions.push(Action::StartSave);
        }
    }

    fn next_state(&self, last: &World, action: Action) -> Option<World> {
        let mut w = last.clone();
        let weak = self.weakening;
        match action {
            Action::Write(file) => {
                w.left.writes -= 1;
                w.disk[file] += 1;
                w.hook = Some(file);
            }
            Action::Append => {
                let file = w.hooked()?;
                w.append(file, weak);
            }
            Action::TornAppend => {
                w.left.tears -= 1;
                w.hooked()?;
                w.file.torn = true;
            }
            Action::MarkAppend => {
                w.left.marks -= 1;
                w.hooked()?;
                // A mark makes its directory if it is gone: a mark only adds `Unknown`.
                w.marks_dir = true;
                w.marks.push(w.marked);
                w.marked += 1;
            }
            Action::Loss => {
                w.left.losses -= 1;
                w.file = JournalFile::default();
            }
            Action::MarksDirLost => {
                w.left.marks_dir_losses -= 1;
                w.marks_dir = false;
                w.marks.clear();
            }
            Action::PowerCut(state) => {
                w.left.cuts -= 1;
                w.file = state.map(|state| w.past[state].clone()).unwrap_or_default();
                w.boot += 1;
                w.hook = None;
                w.saves.clear();
            }
            Action::Kill(running) => {
                w.left.kills -= 1;
                w.saves.remove(running);
            }
            Action::StartSave => {
                w.left.saves -= 1;
                w.remake_if_missing(weak);
                let parsed = w.parse(weak);
                let through =
                    Through { id: parsed.id, below: parsed.next, marks: w.marks.clone(), marks_lost: !w.marks_dir };
                w.saves.push(Save { at: SaveAt::Capture, reads: w.read(weak), through, captured: [None; FILES] });
            }
            Action::SaveStep(running) => {
                let mut save = w.saves.remove(running);
                match save.at {
                    SaveAt::Capture => {
                        for (file, captured) in save.captured.iter_mut().enumerate() {
                            *captured = save.reads.covers(file).then_some(w.disk[file]);
                        }
                        save.at = SaveAt::Publish;
                        w.saves.insert(running, save);
                    }
                    SaveAt::Publish => {
                        for (version, captured) in w.history.iter_mut().zip(save.captured) {
                            *version = (*version).max(captured.unwrap_or(0));
                        }
                        save.at = SaveAt::Clear;
                        w.saves.insert(running, save);
                    }
                    SaveAt::Clear => w.clear(&save.through, weak),
                }
            }
        }
        w.remember();
        Some(w)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("nothing hooked is lost", |model: &Self, w: &World| {
                !w.saves.is_empty()
                    || w.saved_now(model.weakening).iter().zip(w.hooked).all(|(saved, hooked)| *saved >= hooked)
            }),
            Property::sometimes("an append between a save's read and its clear", |_, w: &World| {
                w.saves.iter().any(|save| {
                    save.at != SaveAt::Capture
                        && w.file.header.map(|header| header.id) == save.through.id
                        && w.file.entries.iter().any(|(number, _)| *number >= save.through.below)
                })
            }),
            Property::sometimes("a tear after a save's read", |_, w: &World| !w.saves.is_empty() && w.file.torn),
            Property::sometimes("a loss during a save", |_, w: &World| {
                w.saves.iter().any(|save| w.file.header.map(|header| header.id) != save.through.id)
            }),
            Property::sometimes("a mark after a save's read", |_, w: &World| {
                w.saves.iter().any(|save| w.marks.iter().any(|mark| !save.through.marks.contains(mark)))
            }),
            Property::sometimes("a save reads while another is left to clear", |_, w: &World| w.saves.len() == AT_ONCE),
            Property::sometimes("a power cut brings back an older journal", |_, w: &World| {
                w.file.header.is_some_and(|header| header.boot < w.boot) && w.hooked.iter().any(|hooked| *hooked > 0)
            }),
            Property::sometimes("a mark lost with its directory", |_, w: &World| !w.marks_dir && w.marked > 0),
        ]
    }
}

fn dirty(file: usize) -> Dirty {
    Dirty::Paths([Touched { generation: GenId(1), path: NAMES[file].to_string() }].into())
}

/// What a real read names, as the model says it.
fn reads_of(dirty: &Dirty) -> Reads {
    match dirty {
        Dirty::Unknown => Reads { unknown: true, ..Reads::default() },
        Dirty::Paths(paths) => {
            let mut reads = Reads::default();
            for touched in paths {
                let file = NAMES.iter().position(|name| *name == touched.path).expect("a file of the model");
                reads.files[file] = true;
            }
            reads
        }
    }
}

/// Runs `path`, found in the model with `weak`, on a real file journal and compares, after every step, what a read of
/// it names with what the model's does. `Err` names the first step where they part.
pub fn replay(path: &[(World, Option<Action>)], weak: Weakening) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let journal_at = |boot: u8| FileJournal::in_boot(dir.path(), format!("boot{boot}").as_bytes());
    journal_at(0).made().unwrap();
    let journal_file = dir.path().join("journal");
    // The real file's bytes at each whole state the model keeps for a power cut, in the same order.
    let mut past = vec![std::fs::read(&journal_file).unwrap()];
    // Where each running save's read ended, in the model's order.
    let mut throughs: Vec<RealThrough> = vec![];
    for (step, pair) in path.windows(2).enumerate() {
        let [(before, Some(action)), (after, _)] = pair else { unreachable!("each state but the last has its action") };
        let mut journal = journal_at(before.boot);
        match *action {
            Action::Write(_) => {}
            Action::Append => journal.append(&dirty(before.hook.expect("a hook"))).unwrap(),
            Action::TornAppend => {
                journal.append(&dirty(before.hook.expect("a hook"))).unwrap();
                let len = std::fs::metadata(&journal_file).unwrap().len();
                std::fs::OpenOptions::new().write(true).open(&journal_file).unwrap().set_len(len - 3).unwrap();
            }
            Action::MarkAppend => {
                let lock = hold_lock(dir.path());
                let appended =
                    journal_at(before.boot).until(Some(Instant::now())).append(&dirty(before.hook.expect("a hook")));
                assert!(matches!(appended, Err(Error::Busy(_))), "{appended:?}");
                drop(lock);
            }
            Action::Loss => {
                let _ = std::fs::remove_file(&journal_file);
            }
            Action::MarksDirLost => match std::fs::remove_dir_all(dir.path().join("journal.unknown")) {
                // A weakened model may have made the directory where the file journal did not; the reads part below.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                removed => removed.unwrap(),
            },
            Action::PowerCut(state) => {
                match state {
                    Some(state) => std::fs::write(&journal_file, &past[state]).unwrap(),
                    None => {
                        let _ = std::fs::remove_file(&journal_file);
                    }
                }
                throughs.clear();
            }
            Action::Kill(running) => {
                throughs.remove(running);
            }
            Action::StartSave => throughs.push(journal.open().unwrap().through),
            Action::SaveStep(running) => {
                if before.saves[running].at == SaveAt::Clear {
                    journal.clear_through(&throughs.remove(running)).unwrap();
                }
            }
        }
        if after.past.len() > past.len() {
            // A weakened model may have made a journal the file journal did not: an empty file stands for none.
            past.push(std::fs::read(&journal_file).or_else(|e| missing(e, vec![])).unwrap());
        } else if after.past.is_empty() {
            past.clear();
        }
        let (real, model) = (reads_of(&journal_at(after.boot).open().unwrap().dirty), after.read(weak));
        if real != model {
            return Err(format!("after step {step}, {action:?}: the journal reads {real:?}, the model {model:?}"));
        }
    }
    Ok(())
}

/// `value` where the file is missing; any other error stands.
fn missing<T>(e: std::io::Error, value: T) -> std::io::Result<T> {
    if e.kind() == std::io::ErrorKind::NotFound { Ok(value) } else { Err(e) }
}

fn hold_lock(dir: &Path) -> std::fs::File {
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("journal.lock"));
    let lock = lock.unwrap();
    lock.lock().unwrap();
    lock
}
