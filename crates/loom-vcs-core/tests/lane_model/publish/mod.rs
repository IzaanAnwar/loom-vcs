//! The model of one copy's create, update and archive, with recovery, against kills, power cuts, a writer, and a
//! process that takes the copy's name or plants an entry in loom's area. The outside world flushes what it makes, so a
//! power cut puts at stake only loom's own unflushed changes.
//!
//! Properties:
//! - `honest`: a live generation at the name holds what its lane says it holds, unless the writer changed it (I2).
//! - `foreign kept`: nothing loom did not make is ever removed, or recorded as a build of loom's that a prune would free
//!   (I7).
//! - `no leak`: once the process is done, every generation in loom's area is in a slot the lane names, so it will be
//!   freed.
//! - `retired in place`: once the process is done, every retired generation is in the slot its entry records.
//! - `one role`: no generation the lane has live, or is publishing, is also retired, where a prune would free it.
//! - examples the checker must find, so the properties are not met by never reaching the cases: a fault the copy
//!   recovers from, and an obstruction.
//! - `settles`: once the process is done, the copy is live at its name with the change's tree, or archived, or
//!   obstructed only by what the outside world did; every foreign entry is where its maker put it; and every byte
//!   written into a generation is captured or in a generation the lane names, where a later capture finds it (L1, I7).

mod real_lane;
mod steps;
mod world;

use std::collections::BTreeMap;

use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::decide::publish::LOST_BEFORE_LOCK;
use loom_vcs_core::lanes::lane::PendingKind;
use stateright::{Model, Property};

pub use self::world::World;
use self::world::{Content, Lane, LaneState, Op, Process, RetiredAt, Step, TORN, WRITTEN};
use crate::ns::{Entry, Names, Num, Place};

/// A guard removed from the protocol, to show the guard is needed: the model must then find a counterexample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weakening {
    None,
    /// The build is not flushed before the pending record.
    NoBuildFence,
    /// The pending record is written after the act instead of before it.
    PendingAfterAct,
    /// What is on disk is not flushed before it is observed, so a decision may rest on changes a power cut undoes.
    NoFlushBeforeObserve,
    /// A publish finishes without checking by identity what the act did.
    NoIdentityCheck,
    /// Area cleanup may record a build that a pending record names as abandoned.
    NoNamedBuildRule,
    /// Area cleanup takes any slot for one of loom's builds, without the build log.
    NoBuildLog,
    /// Area cleanup records an abandoned build without first making it durable.
    NoAbandonFence,
    /// The pending record is written without checking that the change still resolves to the built tree.
    NoTargetCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    Create,
    Update,
    Archive,
}

#[derive(Clone, Copy, Debug)]
pub struct PublishModel {
    pub scenario: Scenario,
    pub weakening: Weakening,
    pub faults: u8,
    pub takes: u8,
    pub plants: u8,
    pub moves: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Start,
    Step,
    Kill,
    PowerCut {
        kept: usize,
    },
    /// The writer writes into a generation the lane names, wherever it is.
    Write(Num),
    TakeName,
    /// Another process makes an entry at a slot path: one loom used, or the next one loom will try.
    Plant(Num),
    /// Another copy of the change saves an edit into it.
    MoveChange,
}

/// The number of the entry the outside world plants in a slot.
const PLANTED: u8 = 200;
/// The tracked file's value after another copy's edit.
const MOVED: u8 = 7;

impl Model for PublishModel {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        let original = Content { value: 0, flushed: true, written: false };
        let (names, state, live, tree, op) = match self.scenario {
            Scenario::Create => (Names::default(), LaneState::Reserved, None, 1, Op::Create),
            Scenario::Update => {
                (Names::with(&[(Place::Name, Entry::Gen(1))]), LaneState::Active, Some((1, 0)), 1, Op::Update)
            }
            // After an update: generation 1 retired into the slot of generation 2, which is at the name.
            Scenario::Archive => (
                Names::with(&[(Place::Name, Entry::Gen(2)), (Place::Slot(2), Entry::Gen(1))]),
                LaneState::Active,
                Some((2, 0)),
                0,
                Op::Archive,
            ),
        };
        let retired: BTreeMap<Num, RetiredAt> = match self.scenario {
            Scenario::Archive => [(1, RetiredAt { seen: 0, slot: 2, carry: true })].into(),
            Scenario::Create | Scenario::Update => BTreeMap::new(),
        };
        let content = live.iter().map(|(g, _)| *g).chain(retired.keys().copied()).map(|g| (g, original)).collect();
        let next_number = live.map_or(1, |(g, _)| g) + 1;
        let lane = Lane {
            state,
            live,
            pending: None,
            retired,
            tree,
            obstruction: None,
            build_log: Default::default(),
            foreign_found: Default::default(),
        };
        vec![World {
            names,
            lane,
            content,
            process: None,
            queue: vec![op],
            next_number,
            writes_left: 1,
            faults_left: self.faults,
            takes_left: self.takes,
            plants_left: self.plants,
            moves_left: self.moves,
            asked: None,
            chained: false,
            foreign_home: BTreeMap::new(),
            foreign_removed: false,
            took_name: false,
        }]
    }

    fn actions(&self, w: &World, actions: &mut Vec<Action>) {
        if w.process.is_none() && w.lane.obstruction.is_none() && !w.queue.is_empty() {
            actions.push(Action::Start);
        }
        if w.process.is_some() {
            actions.push(Action::Step);
        }
        if w.faults_left > 0 {
            if w.process.is_some() {
                actions.push(Action::Kill);
            }
            actions.extend((0..=w.names.uncommitted()).map(|kept| Action::PowerCut { kept }));
        }
        if w.writes_left > 0 {
            actions.extend(
                w.named_generations()
                    .into_iter()
                    .filter(|g| w.names.place_of(Entry::Gen(*g)).is_some())
                    .map(Action::Write),
            );
        }
        if w.takes_left > 0 && matches!(w.names.at(Place::Name), Some(Entry::Gen(_) | Entry::Foreign(_))) {
            actions.push(Action::TakeName);
        }
        if w.plants_left > 0 {
            actions.extend((1..=w.next_number).filter(|n| w.names.at(Place::Slot(*n)).is_none()).map(Action::Plant));
        }
        let locked = w.process.as_ref().is_some_and(|p| p.rebuilds >= LOST_BEFORE_LOCK);
        if w.moves_left > 0 && w.lane.state != LaneState::Archived && !locked {
            actions.push(Action::MoveChange);
        }
    }

    fn next_state(&self, last: &World, action: Action) -> Option<World> {
        let mut w = last.clone();
        match action {
            Action::Start => start(&mut w),
            Action::Step => steps::run(&mut w, self.weakening),
            Action::Kill => {
                w.faults_left -= 1;
                w.process = None;
            }
            Action::PowerCut { kept } => power_cut(&mut w, kept),
            Action::Write(g) => write(&mut w, g),
            Action::TakeName => take_name(&mut w),
            Action::Plant(n) => {
                w.plants_left -= 1;
                w.names.make(Place::Slot(n), Entry::Foreign(PLANTED));
                w.names.commit();
                w.foreign_home.insert(PLANTED, Place::Slot(n));
            }
            Action::MoveChange => {
                w.moves_left -= 1;

                w.lane.tree = steps::carry(w.lane.tree, w.lane.tree, MOVED);
            }
        }
        Some(w)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("honest", |_, w: &World| honest(w)),
            Property::always("foreign kept", |_, w: &World| !w.foreign_removed),
            Property::always("settles", |_, w: &World| !is_done(w) || settled(w)),
            Property::always("no leak", |_, w: &World| !is_done(w) || !leaks(w)),
            Property::always("retired in place", |_, w: &World| !is_done(w) || retired_in_place(w)),
            Property::always("one role", |_, w: &World| one_role(w)),
            Property::sometimes("recovers from a fault", |_, w: &World| {
                w.faults_left == 0 && is_done(w) && settled(w) && w.lane.obstruction.is_none()
            }),
            Property::sometimes("obstructed by a taken name", |_, w: &World| w.lane.obstruction.is_some()),
        ]
    }
}

fn start(w: &mut World) {
    let op = w.queue[0];
    let kind = match op {
        Op::Create => PendingKind::Create,
        Op::Update => PendingKind::Update,
        Op::Archive => PendingKind::Archive,
    };
    w.process =
        Some(Process { op, kind, at: Step::Cleanup, building: 0, build_attempts: 0, rebuilds: 0, finish_with: None });
}

fn power_cut(w: &mut World, kept: usize) {
    w.faults_left -= 1;
    w.process = None;
    w.names.cut(kept);
    for content in w.content.values_mut().filter(|c| !c.flushed) {
        *content = Content { value: TORN, flushed: true, written: false };
    }
}

fn write(w: &mut World, g: u8) {
    w.writes_left -= 1;
    if let Some(content) = w.content.get_mut(&g) {
        *content = Content { value: WRITTEN, flushed: true, written: true };
    }
}

/// Another process moves whatever is at the copy's name away, to a place of its own, and puts its own entry there.
fn take_name(w: &mut World) {
    let take = w.takes_left;
    w.takes_left -= 1;
    let moved = w.names.at(Place::Name);
    if w.names.rename(Place::Name, Place::Away(take)) {
        if let Some(Entry::Foreign(n)) = moved {
            w.foreign_home.insert(n, Place::Away(take));
        }
        w.names.make(Place::Name, Entry::Foreign(take));
        w.names.commit();
        w.foreign_home.insert(take, Place::Name);
        w.took_name = true;
    }
}

fn honest(w: &World) -> bool {
    let Some((g, seen)) = w.lane.live else { return true };
    if w.lane.pending.is_some() || w.names.at(Place::Name) != Some(Entry::Gen(g)) {
        return true;
    }
    let content = w.content[&g];
    content.value == seen || content.written
}

fn is_done(w: &World) -> bool {
    w.process.is_none() && (w.lane.obstruction.is_some() || w.queue.is_empty())
}

/// Whether a generation of loom's is left in a slot its lane does not name, so no prune would ever free it.
fn leaks(w: &World) -> bool {
    let named = w.named_at_slots(true);
    w.names.now().into_iter().any(|(place, entry)| match (place, entry) {
        (Place::Slot(n), Entry::Gen(g)) => !named.get(&n).is_some_and(|gens| gens.contains(&g)),
        (Place::Name | Place::Away(_), _) | (_, Entry::Foreign(_)) => false,
    })
}

/// Whether no generation the lane has live, or is publishing, is also retired, where a prune would free it.
fn one_role(w: &World) -> bool {
    let lane = &w.lane;
    let pending = lane.pending.iter().flat_map(|p| p.next.iter().chain(&p.prior));
    !lane.live.iter().chain(pending).any(|(g, _)| lane.retired.contains_key(g))
}

/// Whether every retired generation is in the slot its entry records, where a prune looks for it.
fn retired_in_place(w: &World) -> bool {
    w.lane.retired.iter().all(|(g, r)| w.names.at(Place::Slot(r.slot)) == Some(Entry::Gen(*g)))
}

/// What the outside world did excuses only the obstruction it causes: a taken name, or an entry planted where loom
/// builds or archives. It never excuses a pending publish left without an obstruction, a lane behind its change, a
/// foreign entry loom moved, or a written byte no capture will find.
fn settled(w: &World) -> bool {
    if !w.foreign_at_home() || !writes_reachable(w) {
        return false;
    }
    if let Some(obstruction) = w.lane.obstruction {
        return excused(w, obstruction);
    }
    if w.lane.pending.is_some() {
        return false;
    }
    match (w.lane.state, w.lane.live) {
        (LaneState::Active, Some((g, seen))) => {
            seen == w.asked.unwrap_or(w.lane.tree) && (w.took_name || w.names.at(Place::Name) == Some(Entry::Gen(g)))
        }
        (LaneState::Archived, None) => w.took_name || !matches!(w.names.at(Place::Name), Some(Entry::Gen(_))),
        _ => false,
    }
}

fn excused(w: &World, obstruction: Obstruction) -> bool {
    let planted = w.foreign_home.values().any(|home| matches!(home, Place::Slot(_)));
    match obstruction {
        Obstruction::ForeignAtName | Obstruction::RootMissing => w.took_name,
        Obstruction::ForeignInSlot | Obstruction::SlotTaken => planted,
        _ => false,
    }
}

/// Every byte the writer wrote that no capture has read is in a generation the lane names.
fn writes_reachable(w: &World) -> bool {
    let named = w.named_generations();
    w.content.iter().all(|(g, c)| !c.written || named.contains(g))
}
