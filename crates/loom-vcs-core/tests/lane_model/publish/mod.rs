//! The model of one copy's create, update and archive, with recovery, against kills, power cuts, a writer, and a
//! process that takes the copy's name or plants an entry in loom's area. The outside world flushes what it makes, so a
//! power cut puts at stake only loom's own unflushed changes.
//!
//! Properties:
//! - `honest`: a live generation at the name holds what its lane says it holds, unless the writer changed it (I2).
//! - `foreign kept`: nothing loom did not make is ever removed (I7).
//! - `no leak`: once the process is done, every generation in loom's area is in a slot the lane names, so it will be
//!   freed.
//! - `retired in place`: once the process is done, every retired generation is in the slot its entry records.
//! - examples the checker must find, so the properties are not met by never reaching the cases: a fault the copy
//!   recovers from, and an obstruction.
//! - `settles`: once the process is done, the copy is live at its name with the change's tree, archived, or obstructed
//!   by a foreign entry, and every foreign entry is where its maker put it (L1, I7).

mod real_lane;
mod steps;
mod world;

use std::collections::BTreeMap;

use loom_vcs_core::lanes::lane::PendingKind;
use stateright::{Model, Property};

pub use self::world::World;
use self::world::{Content, Lane, LaneState, Op, Process, Step, TORN, WRITTEN};
use crate::ns::{Entry, Names, Place};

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
    /// Area cleanup may remove a build that a pending record names.
    NoNamedBuildRule,
    /// Area cleanup takes any slot for one of loom's builds, without the build log.
    NoBuildLog,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Start,
    Step,
    Kill,
    PowerCut { kept: usize },
    WriteHeld,
    WriteAtName,
    TakeName,
    PlantSlot,
}

/// A slot number loom never uses, where the outside world plants an entry.
const PLANTED: u8 = 200;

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
            Scenario::Archive => {
                (Names::with(&[(Place::Name, Entry::Gen(1))]), LaneState::Active, Some((1, 0)), 0, Op::Archive)
            }
        };
        let lane = Lane {
            state,
            live,
            pending: None,
            retired: BTreeMap::new(),
            tree,
            obstruction: None,
            build_log: Default::default(),
            foreign_found: Default::default(),
        };
        vec![World {
            names,
            lane,
            content: live.map(|(g, _)| (g, original)).into_iter().collect(),
            process: None,
            queue: vec![op],
            next_number: 2,
            held: live.map(|(g, _)| g),
            writes_left: 1,
            faults_left: self.faults,
            takes_left: self.takes,
            plants_left: self.plants,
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
            if w.held.is_some() {
                actions.push(Action::WriteHeld);
            }
            if matches!(w.names.at(Place::Name), Some(Entry::Gen(_))) {
                actions.push(Action::WriteAtName);
            }
        }
        if w.takes_left > 0 && matches!(w.names.at(Place::Name), Some(Entry::Gen(_))) {
            actions.push(Action::TakeName);
        }
        if w.plants_left > 0 {
            actions.push(Action::PlantSlot);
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
            Action::WriteHeld => {
                let held = w.held.expect("held");
                write(&mut w, held);
            }
            Action::WriteAtName => match w.names.at(Place::Name) {
                Some(Entry::Gen(g)) => write(&mut w, g),
                _ => unreachable!("offered only with a generation at the name"),
            },
            Action::TakeName => take_name(&mut w),
            Action::PlantSlot => {
                w.plants_left -= 1;
                w.names.make(Place::Slot(PLANTED), Entry::Foreign(PLANTED));
                w.names.commit();
                w.foreign_home.insert(PLANTED, Place::Slot(PLANTED));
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
    w.process = Some(Process { op, kind, at: Step::Cleanup, building: 0, finish_with: None });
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

fn take_name(w: &mut World) {
    w.takes_left -= 1;
    if w.names.at(Place::Away).is_none() && w.names.rename(Place::Name, Place::Away) {
        w.names.make(Place::Name, Entry::Foreign(1));
        w.names.commit();
        w.foreign_home.insert(1, Place::Name);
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

/// Whether a generation of loom's is left in a slot its lane does not name, so no reclaim would ever free it.
fn leaks(w: &World) -> bool {
    let named = w.named_slots(true);
    w.names.now().into_iter().any(|(place, entry)| match (place, entry) {
        (Place::Slot(n), Entry::Gen(_)) => !named.contains(&n),
        (Place::Name | Place::Away, _) | (_, Entry::Foreign(_)) => false,
        (_, Entry::Gen(_)) => true,
    })
}

/// Whether every retired generation is in the slot its entry records, where a reclaim looks for it.
fn retired_in_place(w: &World) -> bool {
    w.lane.retired.iter().all(|(g, r)| w.names.at(Place::Slot(r.slot)) == Some(Entry::Gen(*g)))
}

/// A process that took the copy's name excuses only what is at the name: an open after it refuses the copy and names
/// the entry. It never excuses a pending publish, a lane behind its change, or a foreign entry loom moved.
fn settled(w: &World) -> bool {
    if w.lane.obstruction.is_some() {
        return w.took_name && w.foreign_at_home();
    }
    if w.lane.pending.is_some() || !w.foreign_at_home() {
        return false;
    }
    match (w.lane.state, w.lane.live) {
        (LaneState::Active, Some((g, seen))) => {
            seen == w.lane.tree && (w.took_name || w.names.at(Place::Name) == Some(Entry::Gen(g)))
        }
        (LaneState::Archived, None) => w.took_name || !matches!(w.names.at(Place::Name), Some(Entry::Gen(_))),
        _ => false,
    }
}
