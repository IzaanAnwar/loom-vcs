//! The lane engine: creating, updating and archiving copies, recovering an interrupted publish, and pruning retired
//! generations when a person or an agent asks, over any `History` and `CopyBackend`.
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

use crate::lanes::backend::CopyBackend;
use crate::lanes::decide::Obstruction;
use crate::lanes::decide::locality::{Reach, Unproven};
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
    SetAsideReport, prune,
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
    /// Set when a copy is made where nothing proves a retired generation's files unused, so a prune keeps every one
    /// whole: said once at the start, while a person can still choose another volume.
    pub unproven: Option<Unproven>,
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
    /// A capture whose change has several visible commits; it is carried once a person picks one.
    ChangeDivergent,
    /// What was written into a build that was never published.
    NeverPublished,
    /// Bytes a prune set aside that moved since they were saved, or that no record names: the entry is freed once
    /// these are saved.
    SetAside,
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
    /// The change has several visible commits: no update helps until a person picks one.
    ChangeDivergent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Create,
    Update,
    Archive,
}

/// Lane operations over one history and one backend.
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
        let copy = self.reserve(name, change)?;
        let mut report = self.start(copy, Op::Create)?.finish()?;
        let place = self.lane(copy)?.place;
        if let Reach::Unproven(unproven) = self.backend.reach(&place)? {
            report.unproven = Some(unproven);
        }
        Ok((copy, report))
    }

    /// Publishes the change's tree into the copy, after carrying the copy's own edits into the change.
    pub fn update(&mut self, copy: CopyId) -> Result<Report> {
        self.start(copy, Op::Update)?.finish()
    }

    /// Closes the copy: its edits are carried into the change, the copy leaves its name, and the name is free again.
    pub fn archive(&mut self, copy: CopyId) -> Result<Report> {
        self.start(copy, Op::Archive)?.finish()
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
        Run::start(self.history, self.backend, copy, op)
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

/// The copy's lane at the head.
pub(super) fn lane_at(history: &dyn History, copy: CopyId) -> Result<Lane> {
    let head = history.head()?;
    head.lanes.lane(history.nodes(), copy)?.ok_or_else(|| Error::NotFound(format!("copy {copy}")))
}

/// The tree a copy should hold: its change's one visible commit.
pub(super) fn wanted_tree(state: ChangeTree) -> std::result::Result<TreeId, Obstruction> {
    match state {
        ChangeTree::One(tree) => Ok(tree),
        ChangeTree::Divergent => Err(Obstruction::ChangeDivergent),
        ChangeTree::Gone => Err(Obstruction::ChangeGone),
    }
}
