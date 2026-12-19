//! Paths the publish model found, run again through the engine over the memory backend, so the model cannot drift from
//! the code it stands for.
//!
//! Each of the model's steps is one of the engine's, except that the model makes a build in three (allocate, occupy,
//! fence) where the engine makes it in one; what the outside world does between those three, the memory backend's
//! hooks do inside the engine's build. The model numbers generations and slots in the order it makes them, the engine
//! from a counter it also spends on other records, so the two numberings are matched as they appear. After every step
//! of the engine and every act of the outside world, both must hold the same lane record and the same entries at the
//! copy's name and in its slots.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use loom_vcs_core::lanes::decide::prune::State as PruneState;
use loom_vcs_core::lanes::engine::{Op as EngineOp, Paused, Report, Step as EngineStep};
use loom_vcs_core::lanes::history::{FileBytes, History};
use loom_vcs_core::lanes::ids::{CopyId, GenId};
use loom_vcs_core::lanes::lane::{self, Binding, Gen, Lane as EngineLane, PendingKind};
use loom_vcs_core::lanes::memory::{Act, AreaView, During};

use super::world::{CONFLICT, LaneState, Op, Process, Step, World};
use super::{Action, Scenario};
use crate::fixture::{Store, text};
use crate::ns::{Entry, Num, Place};

/// The tracked file whose value the model follows.
const FILE: &str = "a.txt";
const THEIRS: &str = "theirs.txt";

/// Replays `path` from its first state, comparing after every step. A difference names the path's steps.
pub fn replay(scenario: Scenario, path: Vec<(World, Option<Action>)>) {
    let steps: Vec<String> =
        path.iter().map(|(w, action)| format!("{:?} {action:?}", w.process.as_ref().map(|p| p.at))).collect();
    let replayed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay_path(scenario, &path)));
    if let Err(cause) = replayed {
        let last = path.last().map(|(w, _)| format!("{w:?}"));
        panic!(
            "{scenario:?}: {:?}\nsteps (at, action):\n{}\nlast: {last:?}",
            cause.downcast_ref::<String>(),
            steps.join("\n")
        );
    }
}

fn replay_path(scenario: Scenario, path: &[(World, Option<Action>)]) {
    let mut replay = Replay::new(scenario);
    replay.check(&path[0].0, "the start");
    for (n, pair) in path.windows(2).enumerate() {
        let [(before, Some(action)), (after, _)] = pair else { unreachable!("each state but the last has an action") };
        replay.apply(before, *action, after);
        replay.check(after, &format!("action {n}, {action:?}"));
    }
}

struct Replay {
    store: Store,
    copy: CopyId,
    place: Binding,
    run: Option<Paused>,
    /// The engine's number for each of the model's.
    numbers: BTreeMap<Num, GenId>,
    /// The model's number for each of loom's generations and each foreign entry, by the engine's binding.
    gens: HashMap<Binding, Num>,
    foreign: HashMap<Binding, Num>,
    /// Saves to the change made while the engine is inside its build, which reads the change only before.
    moves: Vec<u8>,
    /// Acts of the outside world the memory backend does only once the engine makes its next build: until then the
    /// model's area is ahead of the engine's.
    deferred: bool,
}

impl Replay {
    fn new(scenario: Scenario) -> Self {
        let mut store = Store::with(&[(FILE, "0")]);
        let change = store.change.clone();
        let copy = match scenario {
            Scenario::Create => store.lanes().reserve("copy", &change).unwrap(),
            Scenario::Update | Scenario::Archive => store.create("copy"),
        };
        // The model's Archive starts after an update that left the tracked file as it was; the others start from a
        // change that moved it.
        if scenario == Scenario::Archive {
            store.move_change(&[(FILE, "0"), ("other.txt", "moved")]);
            assert!(store.lanes().update(copy).unwrap().published);
        } else {
            store.move_change(&[(FILE, "1")]);
        }
        let lane = store.lane(copy);
        let mut replay = Self {
            place: lane.place.clone(),
            store,
            copy,
            run: None,
            numbers: BTreeMap::new(),
            gens: HashMap::new(),
            foreign: HashMap::new(),
            moves: vec![],
            deferred: false,
        };
        // The model's first generations: the live one is the last made.
        let retired = replay.store.retired(copy);
        let made: Vec<&Gen> = retired.iter().map(|r| &r.generation).chain(lane.live.as_ref()).collect();
        for (n, generation) in (1..).zip(made) {
            replay.learn(n, generation.id, Some(&generation.binding));
        }
        replay
    }

    fn apply(&mut self, before: &World, action: Action, after: &World) {
        let outside = self.store.outside.clone();
        let inside = inside_build(before);
        match action {
            Action::Start => {
                assert!(self.run.is_none(), "a run is already going");
                let op = match before.queue[0] {
                    Op::Create => EngineOp::Create,
                    Op::Update => EngineOp::Update,
                    Op::Archive => EngineOp::Archive,
                };
                self.run = Some(self.store.lanes().start(self.copy, op).unwrap().pause());
            }
            Action::Step => self.step(before, after),
            Action::Kill => self.run = None,
            Action::PowerCut { .. } => panic!("the memory backend keeps every name; replay paths without power cuts"),
            Action::Write(g) => {
                let generation = self.binding_of(g);
                let bytes = after.content[&g].value.to_string().into_bytes();
                match inside {
                    None => outside.write(&generation, FILE, Some(&bytes)).unwrap(),
                    Some((during, skip)) => {
                        let act = Act::Write { generation, path: FILE.into(), bytes: Some(bytes.into()) };
                        self.deferred = true;
                        outside.during_later(during, skip, act);
                    }
                }
            }
            Action::TakeName => match inside {
                None => outside.take_name(&self.place, &[(THEIRS, b"theirs")]).unwrap(),
                Some((during, skip)) => {
                    let act = Act::TakeName { place: self.place.clone(), files: theirs() };
                    self.deferred = true;
                    outside.during_later(during, skip, act);
                }
            },
            Action::Plant(n) => match self.numbers.get(&n) {
                Some(slot) => outside.plant_slot(&self.place, *slot, &[(THEIRS, b"theirs")]).unwrap(),
                // A number the engine has not reached: the slot of a build it makes now or later.
                None => {
                    let act = Act::PlantBuilding { place: self.place.clone(), files: theirs() };
                    self.deferred = true;
                    outside.during_later(During::Allocate, attempt_of(before, n), act);
                }
            },
            Action::Replace(n) => match (self.numbers.get(&n), inside) {
                (Some(slot), None) => outside.replace_slot(&self.place, *slot, &[(THEIRS, b"theirs")]).unwrap(),
                (None, Some((During::Occupy, skip))) => {
                    let act = Act::ReplaceBuilding { place: self.place.clone(), files: theirs() };
                    self.deferred = true;
                    outside.during_later(During::Occupy, skip, act);
                }
                other => panic!("no replace of {n} at {other:?}"),
            },
            Action::MoveChange => match inside {
                None => self.store.move_change(&[(FILE, &after.lane.tree.to_string())]),
                Some(_) => self.moves.push(after.lane.tree),
            },
        }
    }

    /// One step of the model, and the engine's step it stands for: none for the parts of a build before its fence.
    fn step(&mut self, before: &World, after: &World) {
        let at = before.process.as_ref().expect("a running process").at;
        if matches!(at, Step::LogBuild | Step::MakeBuild) && after.process.is_some() {
            return;
        }
        let paused = self.run.take().expect("the engine runs too");
        let mut lanes = self.store.lanes();
        let mut run = lanes.resume(paused);
        assert_eq!(run.at(), engine_step(at), "the model runs {at:?}");
        let report = run.step().unwrap();
        let paused = run.pause();
        if let (Some(slot), Some(p)) = (paused.archive_slot(), &after.process)
            && at == Step::Save
            && p.kind == PendingKind::Archive
        {
            self.learn(p.building, slot, None);
        }
        match (report, &after.process) {
            (None, Some(process)) => {
                assert_eq!(paused.at(), engine_step(process.at), "after {at:?}");
                self.run = Some(paused);
            }
            (Some(report), None) => self.ended(&report, after),
            (report, process) => panic!("after {at:?} the engine reports {report:?} and the model runs {process:?}"),
        }
        if at == Step::BuildFence || engine_step(at) == EngineStep::Build {
            for tree in std::mem::take(&mut self.moves) {
                self.store.move_change(&[(FILE, &tree.to_string())]);
            }
            assert_eq!(self.store.outside.scheduled(), 0, "after {at:?}, acts the engine's build never reached");
            self.deferred = false;
        }
    }

    fn ended(&mut self, report: &Report, after: &World) {
        assert_eq!(report.obstruction, after.lane.obstruction, "the run's end: {report:?}");
    }

    /// Matches the numbers and entries that appeared, then compares the lane record and the area.
    fn check(&mut self, model: &World, at: &str) {
        let lane = self.store.lane(self.copy);
        let retired = self.store.retired(self.copy);
        let view = self.store.outside.area_view(&self.place).unwrap();
        if !self.deferred {
            self.match_new(model, &lane, &view);
        }

        let ours = |numbers: &BTreeMap<Num, GenId>, n: Num| *numbers.get(&n).unwrap_or_else(|| panic!("{at}: {n}?"));
        let state = match model.lane.state {
            LaneState::Reserved => lane::LaneState::Reserved,
            LaneState::Active => lane::LaneState::Active,
            LaneState::Archived => lane::LaneState::Archived,
        };
        assert_eq!(lane.state, state, "{at}: state");
        let live = model.lane.live.map(|(g, _)| ours(&self.numbers, g));
        assert_eq!(lane.live.as_ref().map(|g| g.id), live, "{at}: live");
        let pending = model.lane.pending.as_ref().map(|p| {
            let (next, prior) =
                (p.next.map(|(g, _)| ours(&self.numbers, g)), p.prior.map(|(g, _)| ours(&self.numbers, g)));
            (p.kind, ours(&self.numbers, p.slot), next, prior)
        });
        let engine_pending = lane
            .pending
            .as_ref()
            .map(|p| (p.kind, p.slot, p.next.as_ref().map(|g| g.id), p.prior.as_ref().map(|g| g.id)));
        assert_eq!(engine_pending, pending, "{at}: pending");
        let model_retired: BTreeSet<_> = model
            .lane
            .retired
            .iter()
            .map(|(g, r)| (ours(&self.numbers, *g), ours(&self.numbers, r.slot), r.carry))
            .collect();
        let engine_retired: BTreeSet<_> =
            retired.iter().map(|r| (r.generation.id, r.slot, r.change.is_some())).collect();
        assert_eq!(engine_retired, model_retired, "{at}: retired");

        if self.deferred {
            return;
        }
        assert_eq!(self.entry(view.name.as_ref(), at), model.names.at(Place::Name), "{at}: the name");
        let back: BTreeMap<GenId, Num> = self.numbers.iter().map(|(n, id)| (*id, *n)).collect();
        for (slot, binding) in &view.slots {
            let n = *back.get(slot).unwrap_or_else(|| panic!("{at}: slot {slot} is not in the model"));
            assert_eq!(self.entry(Some(binding), at), model.names.at(Place::Slot(n)), "{at}: slot {n}");
        }
        let numbered = model.names.now().into_keys().filter_map(|place| match place {
            Place::Slot(n) => self.numbers.get(&n).map(|slot| (n, slot)),
            Place::Name | Place::Away(_) => None,
        });
        for (n, slot) in numbered {
            assert!(view.slots.contains_key(slot), "{at}: the model has slot {n}, the engine has not");
        }
        self.check_values(model, &retired, at);
    }

    /// The bytes behind the records: the change's file, the last capture of each generation carried into it, and the
    /// file at the name. Records can all agree while a capture or a carry saved the wrong bytes.
    fn check_values(&self, model: &World, retired: &[lane::Retired], at: &str) {
        let trees = self.store.history.trees();
        let change = self.store.change_file(FILE).map(value);
        assert_eq!(change, Some(model.lane.tree.to_string()), "{at}: the change");
        for (n, recorded) in &model.lane.retired {
            let id = self.numbers[n];
            let engine = retired.iter().find(|r| r.generation.id == id).expect("compared above");
            assert_eq!(engine.prune, PruneState::Retired, "{at}: retired {n} is not being pruned");
            // A build never published goes to a backup whole when pruned, from what the sweep could know of it, and
            // the model does not follow backups.
            if !recorded.carry {
                continue;
            }
            let captured = trees.file(&engine.last_capture, FILE).unwrap().map(|file| value(text(file.bytes)));
            assert_eq!(captured, Some(recorded.seen.to_string()), "{at}: retired {n}'s last capture");
        }
        if let Some(Entry::Gen(g)) = model.names.at(Place::Name) {
            let engine =
                self.store.outside.read_at_name(trees, &self.place, FILE).unwrap().map(|bytes| value(text(bytes)));
            assert_eq!(engine, Some(model.content[&g].value.to_string()), "{at}: the file at the name");
        }
    }

    /// The model's entry for what the engine holds at a place.
    fn entry(&self, binding: Option<&Binding>, at: &str) -> Option<Entry> {
        let binding = binding?;
        let entry = match (self.gens.get(binding), self.foreign.get(binding)) {
            (Some(g), _) => Entry::Gen(*g),
            (None, Some(f)) => Entry::Foreign(*f),
            (None, None) => panic!("{at}: an entry the model does not have: {binding:?}"),
        };
        Some(entry)
    }

    /// Matches what both sides made since the last check: generations named by the lane, builds in the order both
    /// made them, and entries at places both already number.
    fn match_new(&mut self, model: &World, lane: &EngineLane, view: &AreaView) {
        let mut pairs = vec![];
        pairs.extend(model.lane.live.zip(lane.live.as_ref()).map(|((n, _), g)| (n, g.id, Some(&g.binding))));
        if let (Some(p), Some(e)) = (&model.lane.pending, &lane.pending) {
            pairs.push((p.slot, e.slot, None));
            pairs.extend(p.next.zip(e.next.as_ref()).map(|((n, _), g)| (n, g.id, Some(&g.binding))));
            pairs.extend(p.prior.zip(e.prior.as_ref()).map(|((n, _), g)| (n, g.id, Some(&g.binding))));
        }
        for (n, id, binding) in pairs {
            self.learn(n, id, binding);
        }
        // Builds: the model's in the order it made them, the engine's in its build log.
        let known: BTreeSet<GenId> = self.numbers.values().copied().collect();
        let made = model.content.keys().filter(|n| !self.numbers.contains_key(n)).copied().collect::<Vec<_>>();
        let built: Vec<_> = view.built.iter().filter(|(id, _)| !known.contains(id)).collect();
        for (n, (id, binding)) in made.into_iter().zip(built) {
            self.learn(n, *id, Some(binding));
        }
        // Foreign entries in slots neither side had numbered: the ones planted where a build was to go.
        let known: BTreeSet<GenId> = self.numbers.values().copied().collect();
        let model_new: Vec<(Num, Num)> = model
            .names
            .now()
            .into_iter()
            .filter_map(|(place, entry)| match (place, entry) {
                (Place::Slot(n), Entry::Foreign(f)) if !self.numbers.contains_key(&n) => Some((n, f)),
                _ => None,
            })
            .collect();
        let engine_new: Vec<(&GenId, &Binding)> =
            view.slots.iter().filter(|(id, b)| !known.contains(id) && !self.gens.contains_key(*b)).collect();
        assert_eq!(
            model_new.len(),
            engine_new.len(),
            "entries in slots not yet numbered: {model_new:?}, {engine_new:?}"
        );
        for ((n, f), (id, binding)) in model_new.into_iter().zip(engine_new) {
            self.learn(n, *id, None);
            self.foreign.insert(binding.clone(), f);
        }
        // Foreign entries at places both number.
        let mut at_places: Vec<(Option<&Binding>, Option<Entry>)> =
            vec![(view.name.as_ref(), model.names.at(Place::Name))];
        for (n, id) in &self.numbers {
            at_places.push((view.slots.get(id), model.names.at(Place::Slot(*n))));
        }
        let found: Vec<(Binding, Num)> = at_places
            .into_iter()
            .filter_map(|(binding, entry)| match (binding, entry) {
                (Some(b), Some(Entry::Foreign(f))) if !self.gens.contains_key(b) => Some((b.clone(), f)),
                _ => None,
            })
            .collect();
        for (binding, f) in found {
            let known = self.foreign.insert(binding.clone(), f);
            assert!(known.is_none_or(|k| k == f), "{binding:?} is foreign {k:?} and {f}", k = known);
        }
    }

    fn learn(&mut self, n: Num, id: GenId, binding: Option<&Binding>) {
        let known = *self.numbers.entry(n).or_insert(id);
        assert_eq!(known, id, "the model's {n} is the engine's {known}, and now {id}");
        if let Some(binding) = binding {
            let known = *self.gens.entry(binding.clone()).or_insert(n);
            assert_eq!(known, n, "{binding:?} is the model's {known}, and now {n}");
        }
    }

    fn binding_of(&self, g: Num) -> Binding {
        let found = self.gens.iter().find(|(_, n)| **n == g).map(|(b, _)| b.clone());
        found.unwrap_or_else(|| panic!("the model writes into {g}, which the engine has not made"))
    }
}

/// Where in the engine's build an act of the outside world lands, when the model is inside it: before the slot is
/// checked in the attempt it is at, or after the build is made.
fn inside_build(w: &World) -> Option<(During, u32)> {
    let p: &Process = w.process.as_ref()?;
    let attempt = u32::try_from(p.build_attempts).expect("a few attempts");
    match p.at {
        Step::MakeBuild => Some((During::Allocate, attempt)),
        Step::LogBuild if p.build_attempts > 0 => Some((During::Allocate, attempt)),
        Step::BuildFence => Some((During::Occupy, 0)),
        _ => None,
    }
}

/// Which of the coming build attempts, counted from the next, takes the model's number `n`: the model numbers its
/// attempts in order, one per attempt.
fn attempt_of(w: &World, n: Num) -> u32 {
    let (first, attempt) = match w.process.as_ref() {
        Some(p) if p.at == Step::MakeBuild => (p.building, p.build_attempts),
        Some(p) if p.at == Step::LogBuild => (w.next_number, p.build_attempts),
        _ => (w.next_number, 0),
    };
    let ahead = n.checked_sub(first).unwrap_or_else(|| panic!("{n} was handed out before {first}, and is not known"));
    u32::from(ahead) + u32::try_from(attempt).expect("a few attempts")
}

fn engine_step(step: Step) -> EngineStep {
    match step {
        Step::Cleanup => EngineStep::Cleanup,
        Step::Recover => EngineStep::Recover,
        Step::Ready => EngineStep::Ready,
        Step::Save => EngineStep::Save,
        Step::LogBuild | Step::MakeBuild | Step::BuildFence => EngineStep::Build,
        Step::WritePending => EngineStep::WritePending,
        Step::Act => EngineStep::Act,
        Step::Check => EngineStep::Check,
        Step::Finish => EngineStep::Finish,
        Step::WindowCapture => EngineStep::WindowCapture,
        Step::SwapBack => EngineStep::SwapBack,
        Step::RetireNext => EngineStep::RetireNext,
        Step::DropNext => EngineStep::DropNext,
        Step::RenameBack => EngineStep::RenameBack,
    }
}

/// The model's value for a file's text: the model writes every conflict as one value, the memory history both sides
/// between markers.
fn value(text: String) -> String {
    if text.starts_with("<<<<<<< change\n") { CONFLICT.to_string() } else { text }
}

fn theirs() -> Vec<(String, FileBytes)> {
    vec![(THEIRS.into(), FileBytes::from(&b"theirs"[..]))]
}
