//! The model of a copy's save journal against the hooks that append to it and the saves that read and clear it.
//!
//! Files of one copy are written, each write followed by its hook. The hook opens and locks the journal's directory,
//! then appends to a trusted journal, or removes the token from an untrusted one; its append may tear, or it may give
//! up before it has the lock and remove the token by path. A save reads under its locks: a trusted journal as its
//! entries, an untrusted one reset first, to a new journal holding one `Unknown`, and its token. It captures what it
//! read (every file for `Unknown`), publishes, and clears what it read. Two saves run at once as the copy's lock lets
//! them, and any save may be killed between its steps. A create may run again, while a journal is there: the real one
//! makes a fresh, trusted journal where none is, which is safe only because a create runs before anything is at the
//! copy's name, so no hook can have appended. A person may remove the journal, its token or its directory, three
//! times in all, and a power cut may come.
//!
//! Where the boot is named (`Mode::NamedBoot`), a cut starts a new boot and may bring back any earlier state of the
//! journal and of the token, each on its own. Where it is not (`Mode::Durable`), every write is flushed, and a cut may
//! undo, for each of the two names, what changed since the directory was last flushed; a save's reset counts as
//! flushed only once the save captures, since the save may be killed before its flush. File contents stay as they
//! are: an append is flushed, with the directory, before its hook returns, and a torn one is flushed the same with its
//! bytes torn. A directory's removal is taken as lasting.
//!
//! Property `every owed edit stays covered`, checked in every state: a file whose hook returned with a version the
//! history lacks is named by what a save reading now would read, or by a running save that read it or captured that
//! version. Each weakening removes one guard of the file journal, and the property breaks.
//!
//! The journal's own steps follow `FileJournal`; `replay` runs a path on a real one and compares, after every step,
//! what a read of it names with what the model's does, then checks the property on what the real journal reads.

use stateright::{Model, Property};

/// The copy's files, by index.
pub const FILES: usize = 2;

/// How a power cut is survived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// The journal names its boot and flushes nothing.
    NamedBoot,
    /// No boot is named, so every write is flushed.
    Durable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weakening {
    None,
    /// An append is skipped when the journal already names its file, as if no save could have read that entry.
    DedupAtAppend,
    /// A clear that finds the journal torn writes it again whole, without the torn entry.
    ClearRepairs,
    /// A clear drops entries by number alone, whatever journal the save read.
    NoJournalId,
    /// A journal from another boot is trusted, as if a power cut could only leave what was written last.
    NoBootCheck,
    /// A journal found missing is made again, empty and trusted, before it is appended to or read.
    RemakeOnMissing,
    /// A clear writes the token for the journal its save read.
    ClearMakesToken,
    /// A hook that finds a whole journal without its token writes one for it, then appends.
    HookMakesToken,
    /// A save that reads an untrusted journal walks first and resets it at its clear.
    ResetAfterWalk,
    /// A whole journal from this boot is trusted whether or not its token is there.
    TokenIgnored,
    /// A hook that finds the journal untrusted writes a new one holding its entry, and its token.
    AppendRepairsUntrusted,
    /// A create run again over a journal writes its token.
    CreateRemakesToken,
    /// The hook's process keeps the directory it opened first, and appends through it after it was replaced.
    HookCachesDir,
    /// The token says only that it is there, not which journal it vouches for.
    TokenWithoutId,
    /// A hook that gives up writes nothing, as if the directory were gone.
    HookErrorIsGone,
    /// A hook that finds the journal untrusted leaves its token.
    UntrustedLeftAsIs,
    /// An append flushes its entry but not the directory, which may still hold a reset whose save was killed before
    /// it flushed.
    AppendSkipsDirFlush,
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

/// The journal file. No header and no entries: the file is gone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct JournalFile {
    header: Option<Header>,
    entries: Vec<(u8, Entry)>,
    torn: bool,
}

/// What a read names: every file, or some.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Reads {
    unknown: bool,
    files: [bool; FILES],
}

impl Reads {
    const UNKNOWN: Self = Self { unknown: true, files: [false; FILES] };

    fn covers(&self, file: usize) -> bool {
        self.unknown || self.files[file]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Through {
    id: Option<u8>,
    below: u8,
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
    /// The read reset the journal, which is flushed once the save captures.
    reset: bool,
    /// The read found the journal untrusted and left it, to reset at the clear (`ResetAfterWalk` only).
    reset_at_clear: bool,
}

/// The hook of the file written last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hook {
    file: usize,
    /// It holds the journal's lock.
    locked: bool,
    /// The directory it locked was removed since: what it writes goes where no reader looks.
    stale: bool,
}

/// The directory a hook's process keeps open (`HookCachesDir` only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Host {
    None,
    Fresh,
    Stale,
}

/// How many saves may run at once.
const AT_ONCE: usize = 2;

/// How many of each thing the outside world may still do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Left {
    pub writes: u8,
    pub tears: u8,
    /// Hooks that give up before they have the lock.
    pub fails: u8,
    /// Removals by a person, of the journal, its token or its directory.
    pub deletions: u8,
    pub cuts: u8,
    pub kills: u8,
    pub saves: u8,
    /// Creates run again.
    pub creates: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    /// Each file's version in the copy, in the history, and the last one whose hook returned.
    disk: [u8; FILES],
    history: [u8; FILES],
    hooked: [u8; FILES],
    /// The journal's directory is there.
    dir: bool,
    file: JournalFile,
    /// The id `journal.ok` holds; `None` when it is gone.
    token: Option<u8>,
    boot: u8,
    /// Journals made so far: the next one takes this id.
    made: u8,
    /// What a power cut may bring back of the journal and of the token, besides what they are now.
    files_back: Vec<JournalFile>,
    tokens_back: Vec<Option<u8>>,
    host: Host,
    hook: Option<Hook>,
    /// The saves running, in the order they read the journal.
    saves: Vec<Save>,
    left: Left,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Write(usize),
    HookLock,
    HookAppend,
    TornAppend,
    HookFails,
    CreateAgain,
    JournalLost,
    TokenLost,
    DirLost,
    /// A power cut that brings back that earlier state of the journal and of the token; `None` keeps what is there.
    PowerCut(Option<usize>, Option<usize>),
    Kill(usize),
    StartSave,
    SaveStep(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct JournalModel {
    pub mode: Mode,
    pub weakening: Weakening,
    pub left: Left,
}

impl JournalModel {
    fn is(&self, weakening: Weakening) -> bool {
        self.weakening == weakening
    }
}

impl World {
    fn this_boot(&self, m: &JournalModel, header: Header) -> bool {
        m.mode == Mode::Durable || header.boot == self.boot || m.is(Weakening::NoBootCheck)
    }

    /// The header of a journal that is whole and from this boot, with nothing torn after it.
    fn whole(&self, m: &JournalModel) -> Option<Header> {
        self.file.header.filter(|header| !self.file.torn && self.this_boot(m, *header))
    }

    /// Whether the token vouches for the journal whose header is `header`.
    fn vouched(&self, m: &JournalModel, header: Header) -> bool {
        match m.weakening {
            Weakening::TokenIgnored => true,
            Weakening::TokenWithoutId => self.token.is_some(),
            _ => self.token == Some(header.id),
        }
    }

    fn trusted(&self, m: &JournalModel) -> bool {
        self.whole(m).is_some_and(|header| self.vouched(m, header))
    }

    fn next(&self) -> u8 {
        let next = self.file.header.map_or(0, |header| header.next);
        self.file.entries.iter().map(|(number, _)| number + 1).fold(next, u8::max)
    }

    /// What a save reading the journal now would read.
    fn read(&self, m: &JournalModel) -> Reads {
        if !self.trusted(m) {
            return Reads::UNKNOWN;
        }
        let mut reads = Reads::default();
        for (_, entry) in &self.file.entries {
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

    /// Keeps `old` for a power cut to bring back: where the boot is named every earlier state, where it is not the
    /// state at the directory's last flush.
    fn keep_back<T: PartialEq>(m: &JournalModel, back: &mut Vec<T>, old: T) {
        let keep = match m.mode {
            Mode::NamedBoot => !back.contains(&old),
            Mode::Durable => back.is_empty(),
        };
        if keep {
            back.push(old);
        }
    }

    /// Puts another file at the journal's name.
    fn set_file(&mut self, m: &JournalModel, file: JournalFile) {
        let old = std::mem::replace(&mut self.file, file);
        Self::keep_back(m, &mut self.files_back, old);
    }

    /// Changes what the journal's file holds; only where nothing is flushed can a cut take that back.
    fn change_file(&mut self, m: &JournalModel, change: impl FnOnce(&mut JournalFile)) {
        let old = self.file.clone();
        change(&mut self.file);
        if m.mode == Mode::NamedBoot {
            Self::keep_back(m, &mut self.files_back, old);
        }
    }

    fn set_token(&mut self, m: &JournalModel, token: Option<u8>) {
        if self.token != token {
            let old = std::mem::replace(&mut self.token, token);
            Self::keep_back(m, &mut self.tokens_back, old);
        }
    }

    fn write_whole(&mut self, m: &JournalModel, id: u8, next: u8, entries: Vec<(u8, Entry)>) {
        let header = Some(Header { id, boot: self.boot, next });
        self.set_file(m, JournalFile { header, entries, torn: false });
    }

    /// A flush of the directory: what changed in it stays.
    fn flush(&mut self, m: &JournalModel) {
        if m.mode == Mode::Durable {
            self.files_back.clear();
            self.tokens_back.clear();
        }
    }

    /// Takes the journal's trust away, as a hook does, and flushes that.
    fn distrust(&mut self, m: &JournalModel) {
        self.set_token(m, None);
        self.flush(m);
    }

    /// The weakening that makes a journal found missing again, empty and trusted.
    fn remake_if_missing(&mut self, m: &JournalModel) {
        if m.is(Weakening::RemakeOnMissing) && self.file.header.is_none() {
            let id = self.fresh_id();
            self.write_whole(m, id, 0, vec![]);
            self.set_token(m, Some(id));
        }
    }

    fn hook_returned(&mut self, file: usize) {
        self.hooked[file] = self.disk[file];
        self.hook = None;
    }

    fn append(&mut self, m: &JournalModel, file: usize) {
        self.remake_if_missing(m);
        if m.is(Weakening::HookMakesToken)
            && let Some(header) = self.whole(m)
        {
            self.set_token(m, Some(header.id));
        }
        if !self.trusted(m) {
            match m.weakening {
                Weakening::AppendRepairsUntrusted => {
                    let id = self.fresh_id();
                    self.write_whole(m, id, 1, vec![(0, Entry::File(file))]);
                    self.set_token(m, Some(id));
                }
                Weakening::UntrustedLeftAsIs => {}
                _ => self.distrust(m),
            }
            return;
        }
        let named =
            self.file.entries.iter().any(|(_, entry)| matches!(entry, Entry::Unknown) || *entry == Entry::File(file));
        if m.is(Weakening::DedupAtAppend) && named {
            return;
        }
        let number = self.next();
        self.change_file(m, |journal| journal.entries.push((number, Entry::File(file))));
        self.flush_append(m);
    }

    /// A hook's flush of the directory after its append.
    fn flush_append(&mut self, m: &JournalModel) {
        if !m.is(Weakening::AppendSkipsDirFlush) {
            self.flush(m);
        }
    }

    /// A save's read: a trusted journal as it is, an untrusted one reset first, in a directory made again if gone.
    fn start_save(&mut self, m: &JournalModel) -> Save {
        self.dir = true;
        self.remake_if_missing(m);
        let save = |reads, through, reset, reset_at_clear| Save {
            at: SaveAt::Capture,
            reads,
            through,
            captured: [None; FILES],
            reset,
            reset_at_clear,
        };
        let read_ended = Through { id: self.file.header.map(|header| header.id), below: self.next() };
        if self.trusted(m) {
            return save(self.read(m), read_ended, false, false);
        }
        if m.is(Weakening::ResetAfterWalk) {
            return save(Reads::UNKNOWN, read_ended, false, true);
        }
        let id = self.fresh_id();
        self.write_whole(m, id, 1, vec![(0, Entry::Unknown)]);
        self.set_token(m, Some(id));
        save(Reads::UNKNOWN, Through { id: Some(id), below: 1 }, true, false)
    }

    fn clear(&mut self, m: &JournalModel, save: &Save) {
        if save.reset_at_clear {
            let id = self.fresh_id();
            self.write_whole(m, id, 0, vec![]);
            self.set_token(m, Some(id));
            self.flush(m);
            return;
        }
        if m.is(Weakening::ClearMakesToken) && self.file.header.is_some() {
            self.set_token(m, save.through.id);
        }
        let Some(header) = self.file.header else { return };
        let repairs = m.is(Weakening::ClearRepairs);
        let whole = self.this_boot(m, header) && (!self.file.torn || repairs);
        let this_journal = m.is(Weakening::NoJournalId) || save.through.id == Some(header.id);
        if !(whole && this_journal && self.vouched(m, header)) {
            return;
        }
        let count = self.file.entries.len();
        let kept: Vec<(u8, Entry)> =
            self.file.entries.iter().copied().filter(|(number, _)| *number >= save.through.below).collect();
        if kept.len() == count && !(repairs && self.file.torn) {
            return;
        }
        let next = self.next();
        self.write_whole(m, header.id, next, kept);
        self.flush(m);
    }

    /// Whether every file whose hook returned with a version the history lacks is named by `now`, what a save reading
    /// now would read, or by a running save: one that read it (`reads`, in the saves' order) and has yet to capture, or
    /// one that captured that version.
    fn owed_covered(&self, now: Reads, reads: &[Reads]) -> bool {
        (0..FILES).filter(|file| self.history[*file] < self.hooked[*file]).all(|file| {
            now.covers(file)
                || self.saves.iter().zip(reads).any(|(save, reads)| match save.at {
                    SaveAt::Capture => reads.covers(file),
                    SaveAt::Publish | SaveAt::Clear => save.captured[file].is_some_and(|v| v >= self.hooked[file]),
                })
        })
    }

    fn save_reads(&self) -> Vec<Reads> {
        self.saves.iter().map(|save| save.reads).collect()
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
            dir: true,
            file,
            token: Some(0),
            boot: 0,
            made: 1,
            files_back: vec![],
            tokens_back: vec![],
            host: Host::None,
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
            Some(hook) if !hook.locked => {
                actions.push(Action::HookLock);
                if left.fails > 0 {
                    actions.push(Action::HookFails);
                }
            }
            Some(hook) => {
                actions.push(Action::HookAppend);
                if left.tears > 0 && !hook.stale && w.trusted(self) {
                    actions.push(Action::TornAppend);
                }
            }
        }
        // The journal's lock: a hook holds it from its lock to its append, on the directory it opened; a save's read
        // and clear, and a create, take it at once.
        let journal_free = !w.hook.is_some_and(|hook| hook.locked && !hook.stale);
        if left.creates > 0 && journal_free && w.file.header.is_some() {
            actions.push(Action::CreateAgain);
        }
        if left.deletions > 0 {
            if w.file != JournalFile::default() {
                actions.push(Action::JournalLost);
            }
            if w.token.is_some() {
                actions.push(Action::TokenLost);
            }
            if w.dir {
                actions.push(Action::DirLost);
            }
        }
        if left.cuts > 0 {
            for file in std::iter::once(None).chain((0..w.files_back.len()).map(Some)) {
                for token in std::iter::once(None).chain((0..w.tokens_back.len()).map(Some)) {
                    actions.push(Action::PowerCut(file, token));
                }
            }
        }
        for (running, save) in w.saves.iter().enumerate() {
            if save.at != SaveAt::Clear || journal_free {
                actions.push(Action::SaveStep(running));
            }
            if left.kills > 0 {
                actions.push(Action::Kill(running));
            }
        }
        // The copy's lock is held from a save's read through its publish.
        let copy_free = w.saves.iter().all(|save| save.at == SaveAt::Clear);
        if left.saves > 0 && w.saves.len() < AT_ONCE && copy_free && journal_free {
            actions.push(Action::StartSave);
        }
    }

    fn next_state(&self, last: &World, action: Action) -> Option<World> {
        let mut w = last.clone();
        let m = self;
        match action {
            Action::Write(file) => {
                w.left.writes -= 1;
                w.disk[file] += 1;
                w.hook = Some(Hook { file, locked: false, stale: false });
            }
            Action::HookLock => {
                let hook = w.hook?;
                if m.is(Weakening::HookCachesDir) && w.host == Host::None {
                    w.host = Host::Fresh;
                }
                let cached_stale = m.is(Weakening::HookCachesDir) && w.host == Host::Stale;
                if !w.dir && !cached_stale {
                    // The directory is gone: that already reads as `Unknown`.
                    w.hook_returned(hook.file);
                } else {
                    w.hook = Some(Hook { locked: true, stale: cached_stale, ..hook });
                }
            }
            Action::HookAppend => {
                let hook = w.hook?;
                if !hook.stale {
                    w.append(m, hook.file);
                }
                w.hook_returned(hook.file);
            }
            Action::TornAppend => {
                w.left.tears -= 1;
                let hook = w.hook?;
                // The hook ran its flushes as for any append; its bytes tore on the disk all the same.
                w.change_file(m, |journal| journal.torn = true);
                w.flush_append(m);
                w.hook_returned(hook.file);
            }
            Action::HookFails => {
                w.left.fails -= 1;
                let hook = w.hook?;
                if !m.is(Weakening::HookErrorIsGone) {
                    w.distrust(m);
                }
                w.hook_returned(hook.file);
            }
            Action::CreateAgain => {
                w.left.creates -= 1;
                if m.is(Weakening::CreateRemakesToken) {
                    let id = w.file.header.map(|header| header.id);
                    w.set_token(m, id);
                }
            }
            Action::JournalLost => {
                w.left.deletions -= 1;
                w.set_file(m, JournalFile::default());
            }
            Action::TokenLost => {
                w.left.deletions -= 1;
                w.set_token(m, None);
            }
            Action::DirLost => {
                w.left.deletions -= 1;
                w.dir = false;
                w.file = JournalFile::default();
                w.token = None;
                w.files_back.clear();
                w.tokens_back.clear();
                if w.host == Host::Fresh {
                    w.host = Host::Stale;
                }
                if let Some(hook) = &mut w.hook
                    && hook.locked
                {
                    hook.stale = true;
                }
            }
            Action::PowerCut(file, token) => {
                w.left.cuts -= 1;
                if let Some(file) = file {
                    w.file = w.files_back[file].clone();
                }
                if let Some(token) = token {
                    w.token = w.tokens_back[token];
                }
                if m.mode == Mode::NamedBoot {
                    w.boot += 1;
                }
                w.host = Host::None;
                w.hook = None;
                w.saves.clear();
            }
            Action::Kill(running) => {
                w.left.kills -= 1;
                w.saves.remove(running);
            }
            Action::StartSave => {
                w.left.saves -= 1;
                let save = w.start_save(m);
                w.saves.push(save);
            }
            Action::SaveStep(running) => {
                let mut save = w.saves.remove(running);
                match save.at {
                    SaveAt::Capture => {
                        if save.reset {
                            w.flush(m);
                        }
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
                    SaveAt::Clear => w.clear(m, &save),
                }
            }
        }
        if w.left.cuts == 0 {
            w.files_back.clear();
            w.tokens_back.clear();
        }
        Some(w)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("every owed edit stays covered", |m: &Self, w: &World| {
                w.owed_covered(w.read(m), &w.save_reads())
            }),
            Property::sometimes("an append between a save's read and its clear", |_, w: &World| {
                w.saves.iter().any(|save| {
                    save.at != SaveAt::Capture
                        && w.file.header.map(|header| header.id) == save.through.id
                        && w.file.entries.iter().any(|(number, _)| *number >= save.through.below)
                })
            }),
            Property::sometimes("a tear after a save's read", |_, w: &World| !w.saves.is_empty() && w.file.torn),
            Property::sometimes("trust taken while a save runs", |_, w: &World| {
                !w.saves.is_empty() && w.file.header.is_some() && w.token.is_none()
            }),
            Property::sometimes("a directory lost during a save", |_, w: &World| !w.saves.is_empty() && !w.dir),
            Property::sometimes("a save reads while another is left to clear", |_, w: &World| w.saves.len() == AT_ONCE),
            Property::sometimes("a directory lost while a hook holds it", |_, w: &World| {
                w.hook.is_some_and(|hook| hook.stale)
            }),
            Property::sometimes("a token for another journal", |_, w: &World| {
                w.token.is_some() && w.file.header.is_some_and(|header| w.token != Some(header.id))
            }),
            Property::sometimes("a power cut brings back an older journal", |_, w: &World| {
                w.file.header.is_some_and(|header| header.boot < w.boot) && w.hooked.iter().any(|hooked| *hooked > 0)
            }),
        ]
    }
}

#[cfg(feature = "test-fault")]
pub use self::replay::replay;

/// The replay on a real file journal, whose hooks run in the crash child, built with `test-fault`.
#[cfg(feature = "test-fault")]
mod replay {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::path::Path;
    use std::process::{Child, ChildStderr, Command, Stdio};
    use std::time::{Duration, Instant};

    use loom_vcs_core::Error;
    use loom_vcs_core::fault::PAUSED_AT;
    use loom_vcs_core::lanes::dirty::{Dirty, Touched};
    use loom_vcs_core::lanes::ids::GenId;
    use loom_vcs_core::lanes::journal::{FileJournal, Journal as _, Through};

    use super::{Action, FILES, JournalModel, Mode, Reads, SaveAt, World};

    const NAMES: [&str; FILES] = ["a.txt", "b.txt"];

    fn dirty(file: usize) -> Dirty {
        Dirty::Paths([Touched { generation: GenId(1), path: NAMES[file].to_string() }].into())
    }

    /// What a real read names, as the model says it.
    fn reads_of(dirty: &Dirty) -> Reads {
        match dirty {
            Dirty::Unknown => Reads::UNKNOWN,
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

    /// A journal action in a child process, held once it has the journal's lock, until it is let go or killed. Its
    /// standard error stays open, so it never fails to write there.
    struct Held(Child, BufReader<ChildStderr>);

    impl Held {
        /// Runs the crash child's journal `action` on `dir` and waits until it holds the lock; `None` when it ended
        /// without taking it, as an append does where the directory is gone.
        fn start(dir: &Path, action: &[&str]) -> Result<Option<Self>, String> {
            let mut child = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
                .args(["git", &dir.display().to_string(), "-", "-"])
                .args(action)
                .env("LOOM_VCS_PAUSE_AT", "journal: locked")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let mut stderr = BufReader::new(child.stderr.take().expect("piped"));
            let mut said = String::new();
            loop {
                let mut line = String::new();
                if stderr.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                    break;
                }
                if line.starts_with(PAUSED_AT) {
                    return Ok(Some(Self(child, stderr)));
                }
                said.push_str(&line);
            }
            let status = child.wait().map_err(|e| e.to_string())?;
            if status.success() { Ok(None) } else { Err(format!("{action:?} ended with {status}: {said}")) }
        }

        /// Lets the child go on, and waits for it to end well.
        fn finish(mut self) -> Result<(), String> {
            let mut stdin = self.0.stdin.take().expect("piped");
            stdin.write_all(b"\n").map_err(|e| e.to_string())?;
            drop(stdin);
            let mut said = String::new();
            std::io::Read::read_to_string(&mut self.1, &mut said).map_err(|e| e.to_string())?;
            let status = self.0.wait().map_err(|e| e.to_string())?;
            if status.success() { Ok(()) } else { Err(format!("the held hook ended with {status}: {said}")) }
        }

        fn kill(mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The real bytes at `path`; `None` when there is no file.
    fn bytes(path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok()
    }

    fn put(path: &Path, bytes: Option<&Vec<u8>>) {
        match bytes {
            Some(bytes) => std::fs::write(path, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Keeps `back` as long as the model's, adding what the real file held before the step.
    fn mirror(back: &mut Vec<Option<Vec<u8>>>, model_len: usize, before: &Option<Vec<u8>>) {
        back.truncate(model_len);
        while back.len() < model_len {
            back.push(before.clone());
        }
    }

    /// Runs `path`, found in `model`, on a real file journal, its hooks in child processes held at their lock. After
    /// every step it compares what a read of the real journal names with what the model's does, and checks the
    /// property on what the real journal and its saves read. `Err` names the first step where they part.
    pub fn replay(model: &JournalModel, path: &[(World, Option<Action>)]) -> Result<(), String> {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("journal");
        let (journal_path, token_path) = (dir.join("journal"), dir.join("journal.ok"));
        let boot = |w: &World| match model.mode {
            Mode::NamedBoot => format!("boot{}", w.boot),
            Mode::Durable => String::new(),
        };
        let journal_at = |w: &World| {
            FileJournal::in_boot(&dir, boot(w).as_bytes()).until(Some(Instant::now() + Duration::from_secs(10)))
        };
        std::fs::create_dir(&dir).unwrap();
        journal_at(&path[0].0).made().unwrap();
        let mut files_back: Vec<Option<Vec<u8>>> = vec![];
        let mut tokens_back: Vec<Option<Vec<u8>>> = vec![];
        let mut saves: Vec<(Through, Reads)> = vec![];
        let mut hook: Option<Held> = None;
        for (step, pair) in path.windows(2).enumerate() {
            let [(before, Some(action)), (after, _)] = pair else {
                unreachable!("each state but the last has its action")
            };
            let parted = |what: String| format!("after step {step}, {action:?}: {what}");
            let (file_before, token_before) = (bytes(&journal_path), bytes(&token_path));
            let hooked = || before.hook.expect("a hook").file;
            match *action {
                Action::Write(_) => {}
                Action::HookLock => {
                    hook = Held::start(&dir, &["journal-append", NAMES[hooked()], &boot(before)]).map_err(parted)?;
                }
                Action::HookAppend => hook.take().map_or(Ok(()), Held::finish).map_err(parted)?,
                Action::TornAppend => {
                    hook.take().map_or(Ok(()), Held::finish).map_err(parted)?;
                    let len = std::fs::metadata(&journal_path).map_err(|e| parted(e.to_string()))?.len();
                    std::fs::OpenOptions::new().write(true).open(&journal_path).unwrap().set_len(len - 3).unwrap();
                }
                Action::HookFails => {
                    // A clear through entry 0 drops nothing: the child only holds the lock.
                    let holder = Held::start(&dir, &["journal-clear", "0000000000000000:0", &boot(before)]);
                    let holder = holder.map_err(parted)?;
                    let mut journal = FileJournal::in_boot(&dir, boot(before).as_bytes()).until(Some(Instant::now()));
                    let appended = journal.append(&dirty(hooked()));
                    if let Some(holder) = holder {
                        holder.kill();
                    }
                    if before.dir && !matches!(appended, Err(Error::Busy(_))) {
                        return Err(parted(format!("the hook did not give up: {appended:?}")));
                    }
                }
                Action::CreateAgain => journal_at(before).made().map(drop).map_err(|e| parted(e.to_string()))?,
                Action::JournalLost => put(&journal_path, None),
                Action::TokenLost => put(&token_path, None),
                Action::DirLost => {
                    let removed = std::fs::remove_dir_all(&dir);
                    if cfg!(windows) && hook.is_some() {
                        // Windows refuses to remove a directory a hook holds: the path cannot happen there.
                        assert!(removed.is_err(), "the directory was removed while a hook held it");
                        if let Some(hook) = hook.take() {
                            hook.kill();
                        }
                        return Ok(());
                    }
                    removed.map_err(|e| parted(e.to_string()))?;
                }
                Action::PowerCut(file, token) => {
                    if let Some(hook) = hook.take() {
                        hook.kill();
                    }
                    if let Some(file) = file {
                        put(&journal_path, files_back[file].as_ref());
                    }
                    if let Some(token) = token {
                        put(&token_path, tokens_back[token].as_ref());
                    }
                    saves.clear();
                }
                Action::Kill(running) => {
                    saves.remove(running);
                }
                Action::StartSave => {
                    let open = journal_at(before).open().map_err(|e| parted(e.to_string()))?;
                    saves.push((open.through, reads_of(&open.dirty)));
                }
                Action::SaveStep(running) => {
                    if before.saves[running].at == SaveAt::Clear {
                        let (through, _) = saves.remove(running);
                        journal_at(before).clear_through(&through).map_err(|e| parted(e.to_string()))?;
                    }
                }
            }
            mirror(&mut files_back, after.files_back.len(), &file_before);
            mirror(&mut tokens_back, after.tokens_back.len(), &token_before);
            let real = reads_of(&journal_at(after).peek().map_err(|e| parted(e.to_string()))?);
            let modeled = after.read(model);
            if real != modeled {
                return Err(parted(format!("the journal reads {real:?}, the model {modeled:?}")));
            }
            let save_reads: Vec<Reads> = saves.iter().map(|(_, reads)| *reads).collect();
            if !after.owed_covered(real, &save_reads) {
                return Err(parted("an owed edit is not covered by what the real journal reads".into()));
            }
        }
        if let Some(hook) = hook {
            hook.kill();
        }
        Ok(())
    }
}
