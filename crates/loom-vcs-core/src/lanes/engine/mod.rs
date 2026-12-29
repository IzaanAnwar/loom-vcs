//! The lane engine: creating, updating and archiving copies, saving what was written in them, recovering an
//! interrupted publish, and pruning retired generations when a person or an agent asks, over any `History` and
//! `CopyBackend`.
//!
//! Every operation is a run of steps, and every decision is one of the `decide` functions. The model in
//! `tests/lane_model` calls the same functions from its own copy of the steps, and the paths it finds are replayed step
//! by step on this engine; engine tests cover what the model's copy of the steps does not reach. A run can stop after
//! any step, as a killed process does; the next operation on the copy cleans its area and recovers first.

mod abandon;
mod area;
mod close;
mod costs;
mod prune;
mod retired;
mod run;
mod transact;

use std::time::{Duration, Instant};

use crate::lanes::backend::CopyBackend;
use crate::lanes::decide::Obstruction;
use crate::lanes::dirty::Dirty;
use crate::lanes::history::{ChangeTree, History};
use crate::lanes::ids::{ChangeId, CopyId, TreeId};
use crate::lanes::lane::{Lane, LaneState};
use crate::lanes::name_key::NameKey;
use crate::{Error, Result};

pub use self::area::Found;
pub use self::close::{CloseTarget, close, close_target};
pub use self::costs::{Cost, costs};
pub use self::prune::{
    ArchiveOutcome, Disposition, GenerationReport, Kept, PausedPrune, PruneOptions, PruneReport, PruneStep, Pruning,
    prune,
};
pub use self::run::{Paused, Run, Step};

/// What an operation on a copy did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// A generation was published at the copy's name.
    pub published: bool,
    /// What stopped this operation, or what its own publish found as it finished. Nothing stores it: the next
    /// operation observes the copy again, and `Lanes::abandon` ends what no operation can finish.
    pub obstruction: Option<Obstruction>,
    /// What finishing an earlier run's publish found, such as an entry another process put in a slot loom left. It is
    /// a finding, not a stop: the operation asked for runs after it, and stops only on what blocks it.
    pub recovered: Option<Obstruction>,
    /// Entries loom did not make, found in the copy's area: kept, captured into backups and recorded.
    pub found: Vec<Found>,
    /// What became of writes that landed in a retired generation during the publish.
    pub chain: Chain,
    /// Where the copy stands against its change at the operation's last look; `None` once it is archived or not made
    /// yet.
    pub behind: Option<Behind>,
    /// The backups this operation saved, each with why.
    pub backups: Vec<Backup>,
    /// Why the sweep due after the operation failed. The operation stands; the next one runs the sweep again.
    pub sweep_failed: Option<String>,
    /// Why a save could neither read nor reset the copy's save journal, such as a link in its directory's place or a
    /// copy that cannot be written. The save walked the whole copy, and every save will until this is put right.
    pub journal_unreadable: Option<String>,
    /// What the operation read of the copy is in the history for good: carried into the change, kept in a backup of
    /// a change that is gone or immutable, or found to hold nothing new. Not while the change is divergent: the
    /// backup is not carried yet, so the journal keeps the paths for the save after a person picks a commit.
    pub in_history: bool,
}

/// What became of a save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    Done(Report),
    /// The copy, its journal or the store stayed busy for the whole budget, or the save met a publish an earlier run
    /// left pending: one that needs acting on is left for an update, which `why` tells the person to run, and one
    /// that only needs recording is recorded first. Nothing is lost: the copy's journal keeps what was written, for
    /// the next save.
    Deferred {
        why: String,
        /// What recording an earlier run's publish found, as `Report::recovered`: the publish is no longer pending,
        /// so no later operation reports it again.
        recovered: Option<Obstruction>,
    },
}

/// A tree kept whole in the history, because no change could take it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub tree: TreeId,
    pub why: Why,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// An entry loom did not make, found in the copy's area.
    Foreign,
    /// Ignored files of a generation a prune frees, which never enter a change.
    Ignored,
    /// A capture whose change has no visible commit.
    ChangeGone,
    /// A capture whose change no save may rewrite.
    Immutable,
    /// A capture whose change has several visible commits; it is carried once a person picks one.
    ChangeDivergent,
    /// What was written into a build that was never published.
    NeverPublished,
}

/// Writes that land in the generation an update retires, during its publish, are carried into the change and
/// published by one more update, at most once per operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Chain {
    /// None landed.
    #[default]
    None,
    /// They are published.
    Published,
    /// The update that would publish them stopped.
    Stopped(Obstruction),
    /// More landed during that update too: they are in the change, and the copy is behind it.
    LimitReached,
}

/// Where a copy stands against its change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Behind {
    /// The copy holds the change's tree.
    Current,
    /// The change moved on to `tree`; an update brings the copy there.
    Behind { tree: TreeId },
    /// The change has no visible commit: no update helps, the copy keeps its tree.
    ChangeGone,
    /// The change is no longer ours to save into: no update helps, the copy keeps its tree.
    ChangeImmutable,
    /// The change has several visible commits: no update helps until a person picks one.
    ChangeDivergent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Create,
    Update,
    Archive,
    /// Carries what was written into the change, and publishes no generation.
    Save,
}

/// Lane operations over one history and one backend. `create`, `update` and `archive` then run a sweep of the history
/// when one is due, since a person or an agent asked for them; a hook's save never does.
pub struct Lanes<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
}

impl<'a> Lanes<'a> {
    pub fn new(history: &'a mut dyn History, backend: &'a mut dyn CopyBackend) -> Self {
        Self { history, backend }
    }

    /// Makes a copy named `name` that follows `change`. The name is claimed first, so two copies never share one.
    pub fn create(&mut self, name: &str, change: &ChangeId) -> Result<(CopyId, Report)> {
        let made = self.reserve(name, change).and_then(|copy| Ok((copy, self.start(copy, Op::Create)?.finish()?)));
        self.then_sweep(made, |(_, report)| report)
    }

    /// Publishes the change's tree into the copy, after carrying the copy's own edits into the change.
    pub fn update(&mut self, copy: CopyId) -> Result<Report> {
        let updated = self.start(copy, Op::Update).and_then(Run::finish);
        self.then_sweep(updated, |report| report)
    }

    /// Closes the copy: its edits are carried into the change, the copy leaves its name, and the name is free again.
    pub fn archive(&mut self, copy: CopyId) -> Result<Report> {
        let archived = self.start(copy, Op::Archive).and_then(Run::finish);
        self.then_sweep(archived, |report| report)
    }

    /// Saves what was written in the copy since its last save: the paths `dirty` names, with every path its journal
    /// holds, or the whole live generation when either says `Unknown`. `dirty` goes into the journal first, so a save
    /// that defers or dies leaves it for the next one; the journal lets go of what this save read only once that is
    /// in the history. Never sweeps: a hook's reply must not wait on it.
    ///
    /// Each wait is bounded by `budget`: for the journal's lock, the copy's lock and the store lock. Past it the save
    /// defers, and nothing is lost. Opening the store before the save is the caller's wait: a hook opens it with
    /// `Repo::open_within` and the same budget.
    pub fn save(&mut self, copy: CopyId, dirty: &Dirty, budget: Duration) -> Result<Saved> {
        let until = Instant::now() + budget;
        let bounded = Bounded::new(self, until);
        let saved = bounded.0.save_by(copy, dirty, until);
        drop(bounded);
        match saved {
            Err(Error::Busy(why)) => Ok(Saved::Deferred { why, recovered: None }),
            saved => saved,
        }
    }

    fn save_by(&mut self, copy: CopyId, dirty: &Dirty, until: Instant) -> Result<Saved> {
        let mut journal = self.backend.journal(&lane_at(self.history, copy)?.place, Some(until))?;
        journal.append(dirty)?;
        let mut run = Run::start(self.history, self.backend, copy, Op::Save, Some(until))?;
        // Read under the copy's lock: what any save before this one left open is here. `dirty` is read too, so a save
        // reads what its caller named even when a save that ran since its append took the entry.
        let open = journal.open()?;
        run.read_only(open.dirty.with(dirty));
        let mut saved = run.finish_save()?;
        if let Saved::Done(report) = &mut saved {
            report.journal_unreadable.clone_from(&open.unreadable);
        }
        if let Saved::Done(report) = &saved
            && report.in_history
        {
            match journal.clear_through(&open.through) {
                // What stays open is read again by the next save, which finds it saved.
                Err(Error::Busy(_)) => {}
                cleared => cleared?,
            }
        }
        Ok(saved)
    }

    /// Runs a due sweep once the operation is done, whatever became of it. The sweep is upkeep: it never fails the
    /// operation or holds up its publish, and a sweep that fails is reported in the operation's report.
    fn then_sweep<T>(&mut self, done: Result<T>, report: impl FnOnce(&mut T) -> &mut Report) -> Result<T> {
        let swept = self.history.sweep_if_due();
        let mut done = done?;
        if let Err(err) = swept {
            report(&mut done).sweep_failed = Some(err.to_string());
        }
        Ok(done)
    }

    /// A person's way out of what no operation can finish: a pending publish that recovery refuses, or a copy whose
    /// live generation is gone from its name. Nothing is moved: each entry loom did not make is backed up, recorded and
    /// left where it is, and a generation of loom's retires only where it is found by identity. The pending publish is
    /// dropped; with none of loom's generations at the name, the copy is archived and its name is free again.
    pub fn abandon(&mut self, copy: CopyId) -> Result<Report> {
        abandon::abandon(self.history, self.backend, copy)
    }

    /// An operation as single steps, for a caller that stops between them.
    pub fn start(&mut self, copy: CopyId, op: Op) -> Result<Run<'_>> {
        Run::start(self.history, self.backend, copy, op, None)
    }

    /// A paused run, from where it stopped. It must have been started on this store.
    pub fn resume(&mut self, paused: Paused) -> Run<'_> {
        Run::resume(self.history, self.backend, paused)
    }

    pub fn lane(&self, copy: CopyId) -> Result<Lane> {
        lane_at(self.history, copy)
    }

    /// Claims `name` for a new copy that follows `change`. The copy is made by a `Create` run.
    pub fn reserve(&mut self, name: &str, change: &ChangeId) -> Result<CopyId> {
        let name_key = NameKey::of(name)?;
        let backend = &mut *self.backend;
        let (copy, _) = transact::save(self.history, |c| {
            if let Some(held) = c.lanes.copy_named(c.nodes, &name_key)? {
                return Err(Error::Refused(format!("copy {held} already has the name {name:?}")));
            }
            let copy = CopyId(c.lanes.allocate());
            let place = backend.place_for(copy, name)?;
            let lane = Lane {
                id: copy,
                name_key: name_key.clone(),
                place,
                state: LaneState::Reserved,
                change: change.clone(),
                live: None,
                pending: None,
            };
            c.put(&lane)?;
            Ok(copy)
        })?;
        Ok(copy)
    }
}

/// Bounds the history's waits until it is dropped, however the save ends.
struct Bounded<'l, 'a>(&'l mut Lanes<'a>);

impl<'l, 'a> Bounded<'l, 'a> {
    fn new(lanes: &'l mut Lanes<'a>, until: Instant) -> Self {
        lanes.history.bound_waits(Some(until));
        Self(lanes)
    }
}

impl Drop for Bounded<'_, '_> {
    fn drop(&mut self) {
        self.0.history.bound_waits(None);
    }
}

/// The copy's lane at the head.
pub(super) fn lane_at(history: &dyn History, copy: CopyId) -> Result<Lane> {
    loop {
        let head = history.head()?;
        match head.lanes.lane(history.nodes(), copy) {
            Err(Error::Stale(_)) if transact::moved_on(history, &head.op)? => {}
            read => return read?.ok_or_else(|| Error::NotFound(format!("copy {copy}"))),
        }
    }
}

/// The tree a copy should hold: its change's one visible commit, while the change is ours to save into.
pub(super) fn wanted_tree(state: ChangeTree) -> std::result::Result<TreeId, Obstruction> {
    match state {
        ChangeTree::One(tree) => Ok(tree),
        ChangeTree::Immutable(_) => Err(Obstruction::ChangeImmutable),
        ChangeTree::Divergent => Err(Obstruction::ChangeDivergent),
        ChangeTree::Gone => Err(Obstruction::ChangeGone),
    }
}
