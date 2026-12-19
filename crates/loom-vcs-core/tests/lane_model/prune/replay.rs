//! Paths the prune model found in its replay mode, run again through the engine's stepped prune over the memory
//! backend, so the model cannot drift from the code it stands for.
//!
//! The model takes one system call per step, the engine one backend call per step, so the two meet where an engine
//! step begins, and at the backend's read and root hooks. The engine runs its step when the model leaves the system
//! calls that step stands for. Where they meet, both must hold the same record state, the generation in the same
//! place, the same files in it with the same bytes, the same bytes in the change, and a new last capture exactly when
//! the other has one; a run that ends must end the same way.

use std::collections::BTreeMap;
use std::fmt::Debug;

use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::engine::{Disposition, PausedPrune, PruneOptions, PruneStep, Pruning};
use loom_vcs_core::lanes::history::History;
use loom_vcs_core::lanes::ids::{CopyId, GenId, TreeId};
use loom_vcs_core::lanes::lane::Binding;
use loom_vcs_core::lanes::memory::{Act, During};

use super::fs::{Bytes, Kind, Name};
use super::{Action, Meet, NAME_A, NAME_C, NAME_D, NAME_P, Outcome, PRUNE, ROOT, SLOT, SLOTS, Scenario, Spot, State};
use crate::fixture::Store;

/// The model's files by the memory backend's paths.
const FILES: [(Name, &str); 3] = [(NAME_A, "a"), (NAME_C, "d/c"), (NAME_P, "p")];
const THEIRS: &[u8] = b"theirs";

/// Where the engine first parted from the model: the path's action, the engine step that ran last, and what differs.
#[derive(Debug, PartialEq, Eq)]
pub struct Divergence {
    pub action: usize,
    pub step: Option<PruneStep>,
    pub field: &'static str,
    pub model: String,
    pub engine: String,
}

/// Replays `path` from its first state. A harness fault, a path the replay cannot follow, panics; a difference
/// between the engine and the model is the `Divergence`.
pub fn replay(scenario: Scenario, path: &[(State, Option<Action>)]) -> Result<(), Divergence> {
    let mut replay = Replay::new(scenario);
    replay.check(&path[0].0)?;
    for (n, pair) in path.windows(2).enumerate() {
        let [(before, Some(action)), (after, _)] = pair else { unreachable!("each state but the last has an action") };
        replay.action = n;
        replay.apply(before, *action, after)?;
        let aligned = after.run.as_ref().is_none_or(|run| matches!(run.meet(), Meet::Between { .. }));
        if aligned {
            assert_eq!(replay.store.outside.scheduled(), 0, "action {n}: acts the engine never reached");
            replay.check(after)?;
        }
    }
    Ok(())
}

/// The path's actions, each with the model step it was taken at, for a report.
pub fn describe(path: &[(State, Option<Action>)]) -> String {
    let step = |s: &State| s.run.as_ref().map(super::Run::next_call).unwrap_or_else(|| "idle".into());
    let lines: Vec<String> =
        path.iter().enumerate().map(|(n, (s, action))| format!("{n}: at {} then {action:?}", step(s))).collect();
    lines.join("\n")
}

struct Replay {
    store: Store,
    copy: CopyId,
    place: Binding,
    generation: GenId,
    binding: Binding,
    slot: GenId,
    run: Option<PausedPrune>,
    /// The engine step that ran last, and the path's action being replayed.
    step: Option<PruneStep>,
    action: usize,
    /// The engine's last capture for each of the model's.
    captures: BTreeMap<u8, TreeId>,
}

impl Replay {
    /// A retired generation whose files were written since its last capture: the model's first state.
    fn new(scenario: Scenario) -> Self {
        let saved = bytes((0, 0));
        let mut store = Store::with(&[("a", &saved), ("d/c", &saved)]);
        let copy = store.create("copy");
        let old = store.lane(copy).live.expect("a live generation").binding;
        store.move_change(&[("a", &saved), ("d/c", &saved), ("x", "moved")]);
        assert!(store.lanes().update(copy).unwrap().published);
        let unsaved = bytes((1, 1));
        for (_, path) in &FILES[..2] {
            store.outside.write(&old, path, Some(unsaved.as_bytes())).unwrap();
        }
        if scenario == Scenario::Unreadable {
            store.outside.make_unreadable(&old, "a").unwrap();
        }
        let retired = store.retired(copy).remove(0);
        assert_eq!(retired.generation.binding, old);
        let place = store.lane(copy).place;
        let captures = BTreeMap::from([(0, retired.last_capture.clone())]);
        Self {
            store,
            copy,
            place,
            generation: retired.generation.id,
            binding: old,
            slot: retired.slot,
            run: None,
            step: None,
            action: 0,
            captures,
        }
    }

    fn apply(&mut self, before: &State, action: Action, after: &State) -> Result<(), Divergence> {
        match action {
            Action::Attempt => {
                let options = PruneOptions::default();
                let pruning = Pruning::start(&mut self.store.history, &mut self.store.backend, self.copy, options);
                let pruning = pruning.unwrap();
                assert_eq!(pruning.at(), Some((self.generation, PruneStep::Look)), "the generation is pruned first");
                self.run = Some(pruning.pause());
            }
            Action::Step => return self.step(after),
            Action::Kill => self.run = None,
            Action::LaneStep | Action::Tick | Action::Cut { .. } => panic!("{action:?} is not in the replay mode"),
            event => self.event(before, event, after),
        }
        Ok(())
    }

    /// Runs the engine's steps until it stands where the model does: none while the model is inside one step.
    fn step(&mut self, after: &State) -> Result<(), Divergence> {
        let target = after.run.as_ref().map(super::Run::engine_step);
        let paused = self.run.take().expect("the engine runs too");
        let mut pruning = Pruning::resume(&mut self.store.history, &mut self.store.backend, paused);
        let ours = |at: Option<(GenId, PruneStep)>| at.filter(|(g, _)| *g == self.generation).map(|(_, step)| step);
        while let Some(at) = ours(pruning.at())
            && Some(at) != target
        {
            pruning.step().unwrap();
            self.step = Some(at);
        }
        let now = ours(pruning.at());
        let report = pruning.report().generations.iter().find(|g| g.generation == self.generation).cloned();
        let paused = pruning.pause();
        match (target, report) {
            (Some(target), None) => {
                self.run = Some(paused);
                self.agree("step", Some(target), now)
            }
            (None, Some(report)) => {
                let outcome = after.last.expect("a run that ended reports");
                self.agree("outcome", kind(outcome), disposition_kind(&report.disposition))
            }
            (target, _) => self.agree("step", target, now),
        }
    }

    /// Another process acts, directly between two engine steps or through the hook the model is at.
    fn event(&mut self, before: &State, event: Action, after: &State) {
        let meet = before.run.as_ref().map_or(Meet::Between { copy_locked: false }, super::Run::meet);
        let outside = self.store.outside.clone();
        let generation = self.binding.clone();
        let write = |path: &str, bytes: String| Act::Write {
            generation,
            path: path.into(),
            bytes: Some(bytes.into_bytes().into()),
        };
        let act = match event {
            Action::Write(name) => {
                let path = path_of(name);
                write(path, model_files(after)[path].clone())
            }
            Action::Plant => write("p", model_files(after)["p"].clone()),
            Action::PlantInPrune => {
                outside.plant_prune(&self.place, &[("theirs.txt", THEIRS)]).unwrap();
                return;
            }
            Action::Swap(Spot::Slot) => {
                outside.replace_slot(&self.place, self.slot, &[("theirs.txt", THEIRS)]).unwrap();
                return;
            }
            Action::MoveOut => {
                assert!(outside.move_away(&self.place, &self.binding).unwrap());
                return;
            }
            Action::LaneCapture => {
                self.store.lanes().update(self.copy).unwrap();
                return;
            }
            other => panic!("{other:?} is not in the replay mode"),
        };
        match meet {
            Meet::Between { .. } => {
                let Act::Write { generation, path, bytes } = act else { unreachable!("a write") };
                outside.write(&generation, &path, bytes.as_deref()).unwrap();
            }
            Meet::ReadHook(_) => outside.during(During::Read, act),
            Meet::RootHook => outside.during(During::RemoveRoot, act),
            Meet::Inside => panic!("{event:?} where the engine has no hook"),
        }
    }

    fn check(&mut self, model: &State) -> Result<(), Divergence> {
        let record = self.store.retired(self.copy).into_iter().find(|r| r.generation.id == self.generation);
        self.agree("record", model.record, record.as_ref().map(|r| r.prune))?;
        let location = self.engine_location();
        self.agree("location", model_location(model), location)?;
        self.agree("files", model_files(model), self.engine_files())?;
        let change = |path: &str| self.store.change_file(path);
        let model_change: BTreeMap<&str, String> =
            FILES.iter().filter_map(|(name, path)| model.change.get(name).map(|(b, _)| (*path, bytes(*b)))).collect();
        let engine_change: BTreeMap<&str, String> =
            FILES.iter().filter_map(|(_, path)| change(path).map(|b| (*path, b))).collect();
        self.agree("change", model_change, engine_change)?;
        let Some(record) = record else { return Ok(()) };
        let engine = record.last_capture;
        match self.captures.get(&model.last_capture) {
            Some(known) => self.agree("last capture", known, &engine),
            None => {
                let seen = self.captures.iter().find(|(_, tree)| **tree == engine).map(|(n, _)| *n);
                self.agree("last capture", Some(model.last_capture), seen.or(Some(model.last_capture)))?;
                self.captures.insert(model.last_capture, engine);
                Ok(())
            }
        }
    }

    fn agree<T: PartialEq + Debug>(&self, field: &'static str, model: T, engine: T) -> Result<(), Divergence> {
        if model == engine {
            return Ok(());
        }
        let (model, engine) = (format!("{model:?}"), format!("{engine:?}"));
        Err(Divergence { action: self.action, step: self.step, field, model, engine })
    }

    fn engine_location(&mut self) -> &'static str {
        let items = self.store.backend.area(&self.place).unwrap();
        let ours = items.iter().filter(|item| item.binding == self.binding);
        let mut location = "nowhere";
        for item in ours {
            location = match item.entry {
                AreaEntry::Slot { generation, .. } if generation == self.slot => "slot",
                AreaEntry::Prune => "prune",
                _ => "elsewhere",
            };
        }
        location
    }

    fn engine_files(&self) -> BTreeMap<&'static str, String> {
        let trees = self.store.history.trees();
        FILES
            .iter()
            .filter_map(|(_, path)| {
                let read = self.store.outside.read(trees, &self.binding, path).ok().flatten()?;
                Some((*path, String::from_utf8(read.to_vec()).expect("text")))
            })
            .collect()
    }
}

fn path_of(name: Name) -> &'static str {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, path)| *path).expect("a file the replay follows")
}

/// The bytes the model holds, as the memory backend's text.
fn bytes((first, second): Bytes) -> String {
    format!("{first}.{second}")
}

fn model_location(s: &State) -> &'static str {
    if s.fs.at(SLOTS, SLOT) == Some(ROOT) {
        "slot"
    } else if s.fs.name_of(PRUNE, ROOT).is_some() {
        "prune"
    } else {
        "nowhere"
    }
}

/// The files under the generation's root, wherever it is.
fn model_files(s: &State) -> BTreeMap<&'static str, String> {
    let at = |path: &'static str, file: Option<u8>| match file.map(|obj| s.fs.kind(obj)) {
        Some(Kind::File { bytes: b, .. }) => Some((path, bytes(b))),
        _ => None,
    };
    let c = s.fs.at(ROOT, NAME_D).and_then(|d| s.fs.at(d, NAME_C));
    [at("a", s.fs.at(ROOT, NAME_A)), at("d/c", c), at("p", s.fs.at(ROOT, NAME_P))].into_iter().flatten().collect()
}

fn kind(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Freed => "freed",
        Outcome::Partial { .. } => "partial",
        Outcome::Kept => "kept",
        Outcome::Missing => "missing",
    }
}

fn disposition_kind(disposition: &Disposition) -> &'static str {
    match disposition {
        Disposition::Freed => "freed",
        Disposition::Partial { .. } => "partial",
        Disposition::Kept(_) => "kept",
        Disposition::Missing { .. } => "missing",
    }
}
