//! The model of one copy's create, update, archive and save, with recovery, against kills, power cuts, a writer, and a
//! process that takes the copy's name or plants an entry in loom's area. The outside world flushes what it makes, so a
//! power cut puts at stake only loom's own unflushed changes.
//!
//! Properties:
//! - `honest`: a live generation at the name holds what its lane says it holds, unless the writer changed it.
//! - `foreign kept`: nothing loom did not make is ever removed, or recorded as a build of loom's that a prune would
//!   free.
//! - `no leak`: once the process is done, every generation in loom's area is in a slot the lane names, so it will be
//!   freed.
//! - `retired in place`: once the process is done, every retired generation is in the slot its entry records.
//! - `one role`: no generation the lane has live, or is publishing, is also retired, where a prune would free it.
//! - `a save builds and swaps nothing`: a save never builds, records or acts on a publish of its own, nor acts to
//!   finish one an earlier run left pending.
//! - `continues`: once the outside world stops, the operations left run to their end within a bounded number of steps.
//! - `cleared`: once a person moves aside what obstructs the copy, a fresh run of the same operation completes it.
//! - examples the checker must find, so the properties are not met by never reaching the cases: a fault the copy
//!   recovers from, an obstruction, and, each in a model bounded for it, three rebuilds, three collisions, a write in
//!   both windows of a chained update, a build replaced in its slot before the act, an act another process undoes
//!   twice, a reserved copy archived, and a copy a person abandons.
//! - `settles`: once the process is done, the copy is live at its name with the change's tree, or archived, or
//!   obstructed only by what the outside world did; every foreign entry is where its maker put it; and every byte
//!   written into a generation is captured or in a generation the lane names, where a later capture finds it.

mod real_lane;
mod replay;
mod steps;
mod world;

use std::collections::BTreeMap;

use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::decide::publish::LOST_BEFORE_LOCK;
use loom_vcs_core::lanes::lane::PendingKind;
use stateright::{Model, Property};

pub use self::replay::{describe, replay};
pub use self::world::World;
use self::world::{Content, Lane, LaneState, Op, Pending, Process, RetiredAt, Step, TORN};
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
    /// A foreign entry the area sweep finds stops the operation as an entry in its slot, though it blocks nothing.
    FindingsStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    Create,
    Update,
    Archive,
    /// A save, then an update: the save carries what was written and publishes nothing, so the update that follows
    /// shows whether the save lost or doubled anything.
    Save,
    /// A save meets the publish a killed update or create left pending, at each step where one is pending, and the
    /// operation runs again after it.
    SaveOverPending,
    /// An archive of a copy whose create never published: from a fresh reservation, from a build the create left in
    /// its slot before recording it, and from a create pending before and after its act.
    ArchiveReserved,
}

#[derive(Clone, Copy, Debug)]
pub struct PublishModel {
    pub scenario: Scenario,
    pub weakening: Weakening,
    pub faults: u8,
    pub takes: u8,
    pub plants: u8,
    pub replaces: u8,
    pub moves: u8,
    pub writes: u8,
    /// Exchanges of the name with the pending record's slot, undoing or redoing loom's act.
    pub swaps: u8,
    /// Whether a person may abandon what stops the copy.
    pub abandon: bool,
    /// Whether a fault may be a power cut as well as a kill.
    pub cuts: bool,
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
    /// Another process moves the build out of its slot and puts its own entry there.
    Replace(Num),
    /// Another copy of the change saves an edit into it.
    MoveChange,
    /// Another process exchanges the copy's name with the pending record's slot, as a second publisher would.
    Swap,
    /// A person abandons what no operation can finish.
    Abandon,
}

/// The first number of what the outside world makes; each thing it makes takes the next.
const MADE: u8 = 200;
/// Steps a run takes at most once the outside world stops, and a fresh run after a person clears an obstruction:
/// three rebuilds of eight steps each, recovery, and a chained update, with room to spare.
const STEPS_TO_END: usize = 96;

impl Model for PublishModel {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        if self.scenario == Scenario::SaveOverPending {
            return [Scenario::Update, Scenario::Create]
                .into_iter()
                .flat_map(|scenario| left_pending(PublishModel { scenario, ..*self }))
                .collect();
        }
        if self.scenario == Scenario::ArchiveReserved {
            return self.reserved_states();
        }
        let original = Content { value: 0, flushed: true, written: false };
        let (names, state, live, tree, op) = match self.scenario {
            Scenario::Create => (Names::default(), LaneState::Reserved, None, 1, Op::Create),
            Scenario::ArchiveReserved => unreachable!("its states are the reserved ones"),
            Scenario::Update => {
                (Names::with(&[(Place::Name, Entry::Gen(1))]), LaneState::Active, Some((1, 0)), 1, Op::Update)
            }
            Scenario::Save => {
                (Names::with(&[(Place::Name, Entry::Gen(1))]), LaneState::Active, Some((1, 0)), 1, Op::Save)
            }
            // After an update: generation 1 retired into the slot of generation 2, which is at the name.
            Scenario::Archive => (
                Names::with(&[(Place::Name, Entry::Gen(2)), (Place::Slot(2), Entry::Gen(1))]),
                LaneState::Active,
                Some((2, 0)),
                0,
                Op::Archive,
            ),
            Scenario::SaveOverPending => unreachable!("made from the update and create scenarios"),
        };
        let retired: BTreeMap<Num, RetiredAt> = match self.scenario {
            Scenario::Archive => [(1, RetiredAt { seen: 0, slot: 2, carry: true })].into(),
            Scenario::Create | Scenario::Update | Scenario::Save | Scenario::SaveOverPending => BTreeMap::new(),
            Scenario::ArchiveReserved => unreachable!("its states are the reserved ones"),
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
        vec![self.world(names, lane, content, op, next_number)]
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
            if self.cuts {
                actions.extend((0..=w.names.uncommitted()).map(|kept| Action::PowerCut { kept }));
            }
        }
        if w.writes_left > 0 {
            actions.extend(
                w.named_generations()
                    .into_iter()
                    .filter(|g| w.names.place_of(Entry::Gen(*g)).is_some())
                    .map(Action::Write),
            );
        }
        // An empty name is taken only before a create, which must not build over it.
        let name_free = w.lane.state == LaneState::Reserved && w.lane.pending.is_none();
        if w.takes_left > 0 && (w.names.at(Place::Name).is_some() || name_free) {
            actions.push(Action::TakeName);
        }
        if w.plants_left > 0 {
            actions.extend((1..=w.next_number).filter(|n| w.names.at(Place::Slot(*n)).is_none()).map(Action::Plant));
        }
        if w.replaces_left > 0 {
            // A retired generation moved out of its slot is the prune model's case.
            let built = (1..w.next_number)
                .filter(|n| w.names.at(Place::Slot(*n)) == Some(Entry::Gen(*n)) && !w.lane.retired.contains_key(n));
            actions.extend(built.map(Action::Replace));
        }
        let locked = w.process.as_ref().is_some_and(|p| p.rebuilds >= LOST_BEFORE_LOCK);
        if w.moves_left > 0 && w.lane.state != LaneState::Archived && !locked {
            actions.push(Action::MoveChange);
        }
        // Only generations of loom's are exchanged, so no foreign entry is moved and no retired one leaves its slot. A
        // swap lands before loom looks: between a look and the record it leads to, no check of loom's can see one.
        let slot = w.lane.pending.as_ref().map(|p| Place::Slot(p.slot));
        let both_ours = slot.is_some_and(|slot| {
            [Place::Name, slot].into_iter().all(|place| matches!(w.names.at(place), Some(Entry::Gen(_))))
        });
        let before_a_look =
            w.process.as_ref().is_none_or(|p| matches!(p.at, Step::Cleanup | Step::Recover | Step::Act | Step::Check));
        if w.swaps_left > 0 && both_ours && before_a_look {
            actions.push(Action::Swap);
        }
        if self.abandon && is_done(w) && w.lane.obstruction.is_some() && steps::may_abandon(w) {
            actions.push(Action::Abandon);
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
                plant(&mut w, n);
            }
            Action::Replace(n) => {
                w.replaces_left -= 1;
                let away = Place::Away(w.make());
                w.names.rename(Place::Slot(n), away);
                let foreign = plant(&mut w, n);
                w.replaced.insert(foreign);
            }
            Action::MoveChange => {
                w.moves_left -= 1;
                let moved = w.make();
                w.lane.tree = steps::carry(w.lane.tree, w.lane.tree, moved);
            }
            Action::Swap => {
                w.swaps_left -= 1;
                let slot = w.lane.pending.as_ref().expect("a pending publish").slot;
                w.names.exchange(Place::Name, Place::Slot(slot));
                w.names.commit();
                w.undone = true;
            }
            Action::Abandon => steps::abandon_copy(&mut w, self.weakening),
        }
        Some(w)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut properties = vec![
            Property::always("honest", |_, w: &World| honest(w)),
            Property::always("foreign kept", |_, w: &World| !w.foreign_removed),
            Property::always("settles", |_, w: &World| !is_done(w) || settled(w)),
            Property::always("no leak", |_, w: &World| !is_done(w) || !leaks(w)),
            Property::always("retired in place", |_, w: &World| !is_done(w) || retired_in_place(w)),
            Property::always("one role", |_, w: &World| one_role(w)),
            Property::always("a save builds and swaps nothing", |_, w: &World| !save_publishes(w)),
            Property::always("continues", |m: &Self, w: &World| run_alone(w, m.weakening).is_some()),
        ];
        // A person moves every planted entry out of the copy's slots, and clears what one other act of the outside
        // world did. After several, the copy's places can hold what no move of one entry puts right, and the
        // obstruction reports what is where.
        if self.takes + self.replaces <= 1 {
            properties.push(Property::always("cleared", |m: &Self, w: &World| m.cleared(w)));
        }
        properties.extend(self.examples());
        properties
    }
}

impl PublishModel {
    /// Cases the checker finds when its bounds reach them, so the properties are not met by never reaching the cases.
    /// Each test names the ones its bounds must reach.
    fn examples(&self) -> Vec<Property<Self>> {
        vec![
            Property::sometimes("recovers from a fault", |_, w: &World| {
                w.faults_left == 0 && is_done(w) && settled(w) && w.lane.obstruction.is_none()
            }),
            Property::sometimes("obstructed by the outside world", |_, w: &World| {
                is_done(w) && w.lane.obstruction.is_some() && w.excused
            }),
            Property::sometimes("obstructed by a taken name", |_, w: &World| {
                w.took_name && w.lane.obstruction == Some(Obstruction::ForeignAtName)
            }),
            Property::sometimes("three rebuilds", |_, w: &World| {
                w.process.as_ref().is_some_and(|p| p.rebuilds >= LOST_BEFORE_LOCK)
            }),
            Property::sometimes("three collisions", |_, w: &World| w.lane.obstruction == Some(Obstruction::SlotTaken)),
            Property::sometimes("a write in both windows", |_, w: &World| w.window_writes == [true, true]),
            Property::sometimes("a save meets a pending publish", |_, w: &World| {
                w.process.as_ref().is_some_and(|p| p.op == Op::Save && p.recovering)
            }),
            Property::sometimes("a build replaced before the act", |_, w: &World| {
                let pending = w.lane.pending.as_ref().filter(|p| p.kind == PendingKind::Update);
                let replaced =
                    pending.is_some_and(|p| matches!(w.names.at(Place::Slot(p.slot)), Some(Entry::Foreign(_))));
                replaced && w.process.as_ref().is_some_and(|p| p.at == Step::Act)
            }),
            Property::sometimes("contended", |_, w: &World| w.lane.obstruction == Some(Obstruction::Contended)),
            Property::sometimes("a reserved copy archived", |_, w: &World| {
                is_done(w) && w.closed_reserved && w.lane.state == LaneState::Archived
            }),
            Property::sometimes("abandoned", |_, w: &World| is_done(w) && w.abandoned),
            // A recovered publish's finding does not stop the operation asked for.
            Property::sometimes("a finding, then the operation", |_, w: &World| {
                is_done(w) && w.recovered.is_some() && w.lane.obstruction.is_none() && settled(w)
            }),
        ]
    }

    /// The copy before an archive, when its create never published: reserved with nothing built, with a build logged
    /// and made in its slot but not recorded, and with the create pending before and after its act.
    fn reserved_states(&self) -> Vec<World> {
        let built = Content { value: 1, flushed: true, written: false };
        let lane = |pending: Option<Pending>, logged: bool| Lane {
            state: LaneState::Reserved,
            live: None,
            pending,
            retired: BTreeMap::new(),
            tree: 1,
            obstruction: None,
            build_log: if logged { [1].into() } else { Default::default() },
            foreign_found: Default::default(),
        };
        let pending = Pending { kind: PendingKind::Create, slot: 1, next: Some((1, 1)), prior: None };
        let in_slot = Names::with(&[(Place::Slot(1), Entry::Gen(1))]);
        let at_name = Names::with(&[(Place::Name, Entry::Gen(1))]);
        let content = || BTreeMap::from([(1, built)]);
        vec![
            self.world(Names::default(), lane(None, false), BTreeMap::new(), Op::Archive, 1),
            self.world(in_slot.clone(), lane(None, true), content(), Op::Archive, 2),
            self.world(in_slot, lane(Some(pending.clone()), true), content(), Op::Archive, 2),
            self.world(at_name, lane(Some(pending), true), content(), Op::Archive, 2),
        ]
    }

    fn world(&self, names: Names, lane: Lane, content: BTreeMap<Num, Content>, op: Op, next_number: Num) -> World {
        World {
            names,
            lane,
            content,
            process: None,
            queue: match op {
                Op::Save => vec![Op::Save, Op::Update],
                op => vec![op],
            },
            next_number,
            writes_left: self.writes,
            faults_left: self.faults,
            takes_left: self.takes,
            plants_left: self.plants,
            replaces_left: self.replaces,
            moves_left: self.moves,
            swaps_left: self.swaps,
            made: MADE,
            window_writes: [false; 2],
            asked: None,
            foreign_home: BTreeMap::new(),
            replaced: Default::default(),
            foreign_removed: false,
            took_name: false,
            taken_since_look: false,
            excused: false,
            undone: false,
            closed_reserved: false,
            abandoned: false,
            recovered: None,
        }
    }

    /// Once the copy is obstructed by what the outside world did, a person moves that aside and puts the copy's
    /// generation back at its name; a fresh run of the same operation then completes it.
    fn cleared(&self, w: &World) -> bool {
        if !is_done(w) || w.lane.obstruction.is_none() || !w.excused {
            return true;
        }
        let mut w = w.clone();
        clear(&mut w);
        run_alone(&w, self.weakening).is_some_and(|w| w.lane.obstruction.is_none() && settled(&w))
    }
}

/// The path from an update's or a create's first state to `left`, one of the states a save over a pending publish
/// starts from: the operation started, run alone, and killed with its publish pending. Returns the operation's
/// scenario and the path, which ends at `left` with no action.
fn path_to_left_pending(model: PublishModel, left: &World) -> (Scenario, Vec<(World, Option<Action>)>) {
    for scenario in [Scenario::Update, Scenario::Create] {
        let model = PublishModel { scenario, ..model };
        let mut w = model.init_states().remove(0);
        let mut path = vec![(w.clone(), Some(Action::Start))];
        w = model.next_state(&w, Action::Start).expect("a start");
        while w.process.is_some() {
            path.push((w.clone(), Some(Action::Step)));
            w = model.next_state(&w, Action::Step).expect("a step");
            if killed(&w).as_ref() == Some(left) {
                path.push((w, Some(Action::Kill)));
                path.push((left.clone(), None));
                return (scenario, path);
            }
        }
    }
    panic!("no update or create leaves {left:?} pending")
}

/// The state a kill leaves `w` in while its publish is pending, with a save queued before the operation runs again.
fn killed(w: &World) -> Option<World> {
    let op = w.process.as_ref()?.op;
    w.lane.pending.as_ref()?;
    let mut killed = w.clone();
    killed.process = None;
    killed.queue = vec![Op::Save, op];
    Some(killed)
}

/// Each state where the scenario's one operation, run alone, has a publish pending, as a kill there leaves it, with a
/// save queued before the operation runs again.
fn left_pending(model: PublishModel) -> Vec<World> {
    let mut w = model.init_states().remove(0);
    start(&mut w);
    let mut left = vec![];
    while w.process.is_some() {
        steps::run(&mut w, model.weakening);
        left.extend(killed(&w));
    }
    left
}

/// Runs the operations left, with no fault and nothing from outside, to their end; `None` if they do not end in
/// `STEPS_TO_END` steps.
fn run_alone(w: &World, weak: Weakening) -> Option<World> {
    let mut w = w.clone();
    for _ in 0..STEPS_TO_END {
        if is_done(&w) {
            return Some(w);
        }
        match w.process {
            None => start(&mut w),
            Some(_) => steps::run(&mut w, weak),
        }
    }
    is_done(&w).then_some(w)
}

/// What a person does about an obstruction: every foreign entry at the copy's name or in its area goes elsewhere,
/// out of the copy's reach, and a generation of the copy's that was moved away comes back to the name.
fn clear(w: &mut World) {
    for (place, entry) in w.names.now() {
        if let (Place::Name | Place::Slot(_), Entry::Foreign(n)) = (place, entry) {
            let away = Place::Away(w.make());
            w.names.rename(place, away);
            w.foreign_home.insert(n, away);
        }
    }
    let pending = w.lane.pending.as_ref().map(|p| (p.prior, p.next));
    let at_name = w.lane.live.or(pending.and_then(|(prior, next)| prior.or(next)));
    let away = at_name.and_then(|(g, _)| w.names.place_of(Entry::Gen(g))).filter(|p| matches!(p, Place::Away(_)));
    if let Some(away) = away {
        w.names.rename(away, Place::Name);
    }
    w.names.commit();
    w.took_name = false;
    w.taken_since_look = false;
    w.lane.obstruction = None;
    w.excused = false;
}

/// Another process makes an entry of its own in the slot `n`.
fn plant(w: &mut World, n: Num) -> Num {
    let foreign = w.make();
    w.names.make(Place::Slot(n), Entry::Foreign(foreign));
    w.names.commit();
    w.foreign_home.insert(foreign, Place::Slot(n));
    foreign
}

fn start(w: &mut World) {
    w.recovered = None;
    let op = w.queue[0];
    let kind = steps::kind_of(op);
    w.process = Some(Process {
        op,
        kind,
        at: Step::Cleanup,
        building: 0,
        build_attempts: 0,
        rebuilds: 0,
        finish_with: None,
        recovering: false,
        chained: false,
        reacted: vec![],
    });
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
    let value = w.make();
    if let Some(content) = w.content.get_mut(&g) {
        *content = Content { value, flushed: true, written: true };
    }
    // The window of an update: between its act and its last capture of what it retired.
    let in_window =
        |p: &Process| p.op == Op::Update && matches!(p.at, Step::Check | Step::Finish | Step::WindowCapture);
    if w.process.as_ref().is_some_and(in_window) {
        let chained = w.process.as_ref().is_some_and(|p| p.chained);
        w.window_writes[usize::from(chained)] = true;
    }
}

/// Another process moves whatever is at the copy's name away, to a place of its own, and puts its own entry there.
fn take_name(w: &mut World) {
    w.takes_left -= 1;
    if let Some(moved) = w.names.at(Place::Name) {
        let away = Place::Away(w.make());
        if !w.names.rename(Place::Name, away) {
            return;
        }
        if let Entry::Foreign(n) = moved {
            w.foreign_home.insert(n, away);
        }
    }
    let foreign = w.make();
    w.names.make(Place::Name, Entry::Foreign(foreign));
    w.names.commit();
    w.foreign_home.insert(foreign, Place::Name);
    w.took_name = true;
    w.taken_since_look = true;
    w.undone |= w.lane.pending.is_some();
}

fn honest(w: &World) -> bool {
    let Some((g, seen)) = w.lane.live else { return true };
    if w.lane.pending.is_some() || w.names.at(Place::Name) != Some(Entry::Gen(g)) {
        return true;
    }
    let content = w.content[&g];
    content.value == seen || content.written
}

/// Whether a save is about to build, record or act on a publish.
fn save_publishes(w: &World) -> bool {
    let publishing = |at: Step| {
        matches!(
            at,
            Step::LogBuild
                | Step::MakeBuild
                | Step::BuildFence
                | Step::WritePending
                | Step::Act
                | Step::SwapBack
                | Step::RenameBack
        )
    };
    w.process.as_ref().is_some_and(|p| p.op == Op::Save && publishing(p.at))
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

/// What the outside world did excuses only the obstruction it causes, judged at the look that found it: an entry at
/// the name, or in the slot loom builds or archives into, put there before that look. A lane that settled with another
/// entry at its name is excused only by a take after the run's last look. It never excuses a pending publish left
/// without an obstruction, a lane behind its change, a foreign entry loom moved, or a written byte no capture will
/// find.
fn settled(w: &World) -> bool {
    if !w.foreign_at_home() || !writes_reachable(w) {
        return false;
    }
    if w.lane.obstruction.is_some() {
        return w.excused;
    }
    if w.lane.pending.is_some() {
        return false;
    }
    // A copy a person abandoned may be behind its change: the operation that would have caught it up was given up.
    let caught_up = |seen: u8| w.abandoned || seen == w.asked.unwrap_or(w.lane.tree);
    match (w.lane.state, w.lane.live) {
        (LaneState::Active, Some((g, seen))) => {
            caught_up(seen) && (w.taken_since_look || w.names.at(Place::Name) == Some(Entry::Gen(g)))
        }
        (LaneState::Archived, None) => w.taken_since_look || !matches!(w.names.at(Place::Name), Some(Entry::Gen(_))),
        _ => false,
    }
}

/// Every byte the writer wrote that no capture has read is in a generation the lane names, or in one another process
/// moved out of loom's area before it was published.
fn writes_reachable(w: &World) -> bool {
    let named = w.named_generations();
    let moved_out = |g: &Num| matches!(w.names.place_of(Entry::Gen(*g)), Some(Place::Away(_)));
    w.content.iter().all(|(g, c)| !c.written || named.contains(g) || moved_out(g))
}
