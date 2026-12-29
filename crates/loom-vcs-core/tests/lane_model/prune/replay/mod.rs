//! Paths the prune model found in its replay mode, run again through the engine's stepped prune over a backend, so the
//! model cannot drift from the code it stands for.
//!
//! The model takes one system call per step, the engine one backend call per step, so the two meet where an engine
//! step begins, and at the backend's hooks, where the world does what the model's events do. The engine runs its step when the model leaves the system
//! calls that step stands for. Where they meet, both must hold the same record state, the generation in the same
//! place, the same files in it with the same bytes, the same bytes in the change and in the backups of the ignored
//! file, and a new last capture exactly when the other has one; a run that ends must end the same way.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

#[cfg(all(unix, feature = "test-fault"))]
mod directory;
mod memory;

use loom_vcs_core::lanes::backend::{CopyBackend, HeldBy};
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::engine::{
    Disposition, Kept as EngineKept, PausedPrune, PruneOptions, PruneStep, Pruning, prune,
};
use loom_vcs_core::lanes::history::History;
use loom_vcs_core::lanes::ids::{CopyId, GenId, TreeId};
use loom_vcs_core::lanes::lane::Binding;

use super::fs::{Bytes, Kind, Name};
use super::{
    Action, Backend, Kept, LeftKind, Meet, NAME_A, NAME_C, NAME_D, NAME_I, NAME_K, NAME_P, Outcome, PRUNE, ROOT, SLOT,
    SLOTS, Scenario, Spot, State,
};
use crate::disk::Disk;
use crate::divergence::{Divergence, agree};
use crate::fixture::Store;

#[cfg(all(unix, feature = "test-fault"))]
pub use self::directory::OnDisk;
pub use self::memory::InMemory;

/// Where a replay runs: a backend, and the other processes that act inside its steps as the model's events do.
pub trait World: Sized {
    type Disk: Disk;
    /// What the model's replay mode keeps to, so its paths can be replayed here.
    const BACKEND: Backend;
    /// The world around a store the replay set up.
    fn new(store: &mut Store<Self::Disk>) -> Self;
    /// Does `deed` now, between two of the engine's steps.
    fn act(&mut self, deed: Deed);
    /// Has `deed` done once, when a run inside `stepping` reaches `hook`.
    fn schedule(&mut self, hook: Hook, deed: Deed);
    /// How many scheduled deeds were not done yet.
    fn scheduled(&self) -> usize;
    /// Runs `steps`, some of the engine's steps, with the scheduled deeds done at their hooks; `None` when a deed
    /// killed the run.
    fn stepping<T>(&mut self, steps: impl FnOnce() -> T) -> Option<T>;
    /// Moves the clock a prune's read starts at past every stamp a file holds now.
    fn tick(&mut self);
}

/// Where inside a backend's step another process acts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// The read of the file at this path is done and its stat after the read not yet taken.
    Read(&'static str),
    /// The record says the root is being removed and the run has not yet looked for it.
    FindRoot,
    /// The run moved something from the slot into the prune area and has not yet checked what.
    Moved,
    /// The walk checked the file at this path and has not yet unlinked it.
    Unlink(&'static str),
    /// The run found the root at its name in the prune area and has not yet removed it.
    RmdirRoot,
}

/// What another process does at a hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deed {
    /// Writes `bytes` to the file at `path` in the generation, wherever it is.
    Write { generation: Binding, path: &'static str, bytes: String },
    /// Exchanges the file at `path` in the generation with a file of its own outside.
    Swap { generation: Binding, path: &'static str },
    /// Exchanges the generation's root, at its name in the prune area, with an empty directory of its own.
    SwapRoot { generation: Binding },
    /// Stops the run there, as a kill does.
    Kill,
}

/// The model's files by their paths: the two it saved, the plant, the ignored file and the cache entry, which is a file
/// in the declared cache `k`, since a cache on disk is a directory.
const FILES: [(Name, &str); 5] = [(NAME_A, "a"), (NAME_C, "d/c"), (NAME_P, "p"), (NAME_I, "i"), (NAME_K, "k/x")];
const THEIRS: &[u8] = b"theirs";

/// Replays `path` from its first state in the world `W`. A harness fault, a path the replay cannot follow, panics with
/// the path's steps; a difference between the engine and the model is the `Divergence`.
pub fn replay<W: World>(scenario: Scenario, path: &[(State, Option<Action>)]) -> Result<(), Divergence<PruneStep>> {
    let replayed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay_path::<W>(scenario, path)));
    replayed.unwrap_or_else(|cause| {
        let cause =
            cause.downcast_ref::<String>().cloned().or_else(|| cause.downcast_ref::<&str>().map(|s| s.to_string()));
        panic!("{scenario:?}: {cause:?}\n{}", describe(path))
    })
}

fn replay_path<W: World>(scenario: Scenario, path: &[(State, Option<Action>)]) -> Result<(), Divergence<PruneStep>> {
    let mut replay = Replay::<W>::new(scenario);
    replay.check(&path[0].0)?;
    for (n, pair) in path.windows(2).enumerate() {
        let [(before, Some(action)), (after, _)] = pair else { unreachable!("each state but the last has an action") };
        replay.action = n;
        replay.apply(before, *action, after)?;
        let aligned = after.run.as_ref().is_none_or(|run| matches!(run.meet(), Meet::Between { .. }));
        if aligned {
            assert_eq!(replay.world.scheduled(), 0, "action {n}: deeds the engine never reached");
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

struct Replay<W: World> {
    store: Store<W::Disk>,
    world: W,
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
    /// Backups the setup made, before the model's first state.
    setup_backups: usize,
}

impl<W: World> Replay<W> {
    /// A retired generation whose files were written since its last capture: the model's first state.
    fn new(scenario: Scenario) -> Self {
        let (saved, unsaved) = (bytes((0, 0)), bytes((1, 1)));
        let mut store = Store::<W::Disk>::with(&[("a", &saved), ("d/c", &saved)]);
        store.ignore("i");
        store.cache("k");
        let copy = store.create("copy");
        if scenario == Scenario::Writes {
            // The model's ignored file was never written since its generation's build: it is written in the
            // generation before, carried into the next by the update, and that first generation is pruned away.
            store.write(copy, "i", &unsaved);
            store.move_change(&[("a", &saved), ("d/c", &saved), ("w", "before")]);
            assert!(store.lanes().update(copy).unwrap().published);
            let report = prune(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
            assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
        }
        let setup_backups = store.history.backups().len();
        let old = store.lane(copy).live.expect("a live generation").binding;
        store.move_change(&[("a", &saved), ("d/c", &saved), ("x", "moved")]);
        assert!(store.lanes().update(copy).unwrap().published);
        let written = if scenario == Scenario::Writes { ["a", "d/c", "k/x"].as_slice() } else { &["a", "d/c"] };
        for path in written {
            store.outside.write(&old, path, Some(unsaved.as_bytes())).unwrap();
        }
        if scenario == Scenario::Unreadable {
            store.outside.make_unreadable(&old, "a").unwrap();
        }
        let retired = store.retired(copy).remove(0);
        assert_eq!(retired.generation.binding, old);
        let place = store.lane(copy).place;
        let captures = BTreeMap::from([(0, retired.last_capture.clone())]);
        let world = W::new(&mut store);
        Self {
            store,
            world,
            copy,
            place,
            generation: retired.generation.id,
            binding: old,
            slot: retired.slot,
            run: None,
            step: None,
            action: 0,
            captures,
            setup_backups,
        }
    }

    fn apply(&mut self, before: &State, action: Action, after: &State) -> Result<(), Divergence<PruneStep>> {
        match action {
            Action::Attempt => {
                let options = PruneOptions::default();
                let pruning = Pruning::start(&mut self.store.history, &mut self.store.backend, self.copy, options);
                let pruning = pruning.unwrap();
                assert_eq!(pruning.at(), Some((self.generation, PruneStep::Look)), "the generation is pruned first");
                self.run = Some(pruning.pause());
            }
            Action::Step => return self.step(after),
            Action::Kill if before.run.as_ref().map(super::Run::meet) == Some(Meet::Moved) => self.kill_inside_move(),
            Action::Kill => self.run = None,
            Action::Tick => self.world.tick(),
            Action::LaneStep | Action::Cut { .. } => panic!("{action:?} is not in the replay mode"),
            event => self.event(before, event, after),
        }
        Ok(())
    }

    /// Runs the engine's steps until it stands where the model does: none while the model is inside one step.
    fn step(&mut self, after: &State) -> Result<(), Divergence<PruneStep>> {
        let target = after.run.as_ref().map(super::Run::engine_step);
        let paused = self.run.take().expect("the engine runs too");
        let (store, generation) = (&mut self.store, self.generation);
        let ours = |at: Option<(GenId, PruneStep)>| at.filter(|(g, _)| *g == generation).map(|(_, step)| step);
        let stepped = self.world.stepping(|| {
            let mut pruning = Pruning::resume(&mut store.history, &mut store.backend, paused);
            let mut ran = None;
            while let Some(at) = ours(pruning.at())
                && Some(at) != target
            {
                pruning.step().unwrap();
                ran = Some(at);
            }
            let now = ours(pruning.at());
            let report = pruning.report().generations.iter().find(|g| g.generation == generation).cloned();
            (pruning.pause(), now, report, ran)
        });
        let (paused, now, report, ran) = stepped.expect("no kill was scheduled");
        self.step = ran.or(self.step);
        match (target, report) {
            (Some(target), None) => {
                self.run = Some(paused);
                self.agree("step", Some(target), now)
            }
            (None, Some(report)) => {
                let outcome = after.last.expect("a run that ended reports");
                self.agree("outcome", model_ended(outcome, &after.last_left), engine_ended(&report.disposition))
            }
            (target, _) => self.agree("step", target, now),
        }
    }

    /// The run stops between its move and the check of what it moved: the engine runs its move with a kill there.
    fn kill_inside_move(&mut self) {
        self.world.schedule(Hook::Moved, Deed::Kill);
        let (store, paused) = (&mut self.store, self.run.take().expect("the engine runs too"));
        let killed = self.world.stepping(|| Pruning::resume(&mut store.history, &mut store.backend, paused).step());
        assert!(killed.is_none(), "the move ended without reaching its kill");
        self.step = Some(PruneStep::Move);
    }

    /// Another process acts, directly between two engine steps or through the hook the model is at.
    fn event(&mut self, before: &State, event: Action, after: &State) {
        let meet = before.run.as_ref().map_or(Meet::Between { copy_locked: false }, super::Run::meet);
        let outside = self.store.outside.clone();
        let generation = self.binding.clone();
        let write = |path: &'static str| Deed::Write {
            generation: generation.clone(),
            path,
            bytes: model_files(after)[path].clone(),
        };
        let deed = match event {
            Action::Write(name) => write(path_of(name)),
            Action::Plant => write("p"),
            Action::Swap(Spot::A) => Deed::Swap { generation, path: path_of(NAME_A) },
            Action::Swap(Spot::C) => Deed::Swap { generation, path: path_of(NAME_C) },
            Action::Swap(Spot::Root) => Deed::SwapRoot { generation },
            Action::PlantInPrune => {
                outside.plant_prune(&self.place, &[("theirs.txt", THEIRS)]).unwrap();
                return;
            }
            // The generation is moved away first, so its files stay where the replay reads them.
            Action::Swap(Spot::Slot) => {
                assert!(outside.move_away(&self.place, &self.binding).unwrap());
                outside.plant_slot(&self.place, self.slot, &[("theirs.txt", THEIRS)]).unwrap();
                return;
            }
            Action::MoveOut => {
                assert!(outside.move_away(&self.place, &self.binding).unwrap());
                return;
            }
            // Real directories capture a retired generation only while a look sees a process holding it, so the
            // writer that wrote it holds it through the update.
            Action::LaneCapture => {
                if !before.held {
                    outside.hold(&self.binding, HeldBy::Descriptor).unwrap();
                }
                self.store.lanes().update(self.copy).unwrap();
                if !before.held {
                    outside.release(&self.binding).unwrap();
                }
                return;
            }
            Action::Acquire => {
                outside.hold(&self.binding, HeldBy::Descriptor).unwrap();
                return;
            }
            other => panic!("{other:?} is not in the replay mode"),
        };
        let hook = match meet {
            Meet::Between { .. } => return self.world.act(deed),
            Meet::Read(name) => Hook::Read(path_of(name)),
            Meet::FindRoot => Hook::FindRoot,
            Meet::Unlink(name) => Hook::Unlink(path_of(name)),
            Meet::RmdirRoot => Hook::RmdirRoot,
            Meet::Moved | Meet::Inside => panic!("{event:?} where the engine has no hook"),
        };
        self.world.schedule(hook, deed);
    }

    fn check(&mut self, model: &State) -> Result<(), Divergence<PruneStep>> {
        let record = self.store.retired(self.copy).into_iter().find(|r| r.generation.id == self.generation);
        self.agree("record", model.record, record.as_ref().map(|r| r.prune))?;
        let location = self.engine_location();
        self.agree("location", model_location(model), location)?;
        let foreign = self.engine_foreign();
        self.agree("foreign", model_foreign(model), foreign)?;
        self.agree("files", model_files(model), self.engine_files())?;
        let change = |path: &str| self.store.change_file(path);
        let model_change: BTreeMap<&str, String> =
            FILES.iter().filter_map(|(name, path)| model.change.get(name).map(|(b, _)| (*path, bytes(*b)))).collect();
        let engine_change: BTreeMap<&str, String> =
            FILES.iter().filter_map(|(_, path)| change(path).map(|b| (*path, b))).collect();
        self.agree("change", model_change, engine_change)?;
        let model_backups: Vec<String> = model.backups.iter().map(|b| bytes(*b)).collect();
        self.agree("backups", model_backups, self.engine_backups())?;
        let Some(record) = record else { return Ok(()) };
        let engine = record.last_capture;
        match self.captures.get(&model.last_capture) {
            Some(known) => self.agree("last capture", known, &engine),
            None => {
                let seen = self.captures.iter().find(|(_, tree)| **tree == engine).map(|(n, _)| *n);
                self.agree("last capture", Some(model.last_capture), seen.or(Some(model.last_capture)))?;
                // A new capture is the change as that save left it: the same tree, file by file, on both sides.
                let trees = self.store.history.trees();
                let saved = |path: &str| trees.file(&engine, path).unwrap().map(|file| text(&file.bytes));
                let model_saved: BTreeMap<&str, String> = [(NAME_A, "a"), (NAME_C, "d/c")]
                    .into_iter()
                    .filter_map(|(name, path)| model.change.get(&name).map(|(b, _)| (path, bytes(*b))))
                    .collect();
                let engine_saved: BTreeMap<&str, String> =
                    ["a", "d/c"].into_iter().filter_map(|path| saved(path).map(|b| (path, b))).collect();
                self.agree("last capture", model_saved, engine_saved)?;
                self.captures.insert(model.last_capture, engine);
                Ok(())
            }
        }
    }

    fn agree<T: PartialEq + Debug>(
        &self,
        field: &'static str,
        model: T,
        engine: T,
    ) -> Result<(), Divergence<PruneStep>> {
        agree(self.action, self.step, field, model, engine)
    }

    /// The copy's area as the backend lists it, each entry with whether it is the generation.
    fn engine_area(&mut self) -> Vec<(bool, AreaEntry)> {
        let backend = &mut self.store.backend;
        let items = backend.area(&self.place).unwrap();
        items.into_iter().map(|item| (backend.same_entry(&item.binding, &self.binding).unwrap(), item.entry)).collect()
    }

    fn engine_location(&mut self) -> &'static str {
        let area = self.engine_area();
        let ours = area.iter().filter(|(ours, _)| *ours).map(|(_, entry)| entry);
        let mut location = "nowhere";
        for entry in ours {
            location = match *entry {
                AreaEntry::Slot { generation, .. } if generation == self.slot => "slot",
                AreaEntry::Prune => "prune",
                _ => "elsewhere",
            };
        }
        location
    }

    /// Whether something else is in the generation's slot, and how many entries the prune area holds besides it.
    fn engine_foreign(&mut self) -> (bool, usize) {
        let area = self.engine_area();
        let theirs: Vec<AreaEntry> = area.into_iter().filter(|(ours, _)| !ours).map(|(_, entry)| entry).collect();
        let slot =
            theirs.iter().any(|entry| matches!(entry, AreaEntry::Slot { generation, .. } if *generation == self.slot));
        (slot, theirs.iter().filter(|entry| **entry == AreaEntry::Prune).count())
    }

    /// The ignored file in each backup, oldest first.
    fn engine_backups(&self) -> Vec<String> {
        let trees = self.store.history.trees();
        let backups = self.store.history.backups().iter().skip(self.setup_backups);
        let ignored = backups.filter_map(|tree| trees.file(tree, "i").unwrap());
        ignored.map(|file| text(&file.bytes)).collect()
    }

    fn engine_files(&self) -> BTreeMap<&'static str, String> {
        let trees = self.store.history.trees();
        FILES
            .iter()
            .filter_map(|(_, path)| {
                let read = self.store.outside.read(trees, &self.binding, path).ok().flatten()?;
                Some((*path, text(&read)))
            })
            .collect()
    }
}

fn path_of(name: Name) -> &'static str {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, path)| *path).expect("a file the replay follows")
}

/// A file's bytes as the replay writes them: text.
fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("text")
}

/// The bytes the model holds, as the memory backend's text.
fn bytes((first, second): Bytes) -> String {
    format!("{first}.{second}")
}

fn model_foreign(s: &State) -> (bool, usize) {
    let slot = s.fs.at(SLOTS, SLOT).is_some_and(|obj| obj != ROOT);
    (slot, s.fs.list(PRUNE).into_iter().filter(|name| s.fs.at(PRUNE, *name) != Some(ROOT)).count())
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
    let top = FILES.into_iter().filter(|(name, _)| *name != NAME_C).map(|(name, path)| at(path, s.fs.at(ROOT, name)));
    top.chain([at("d/c", c)]).flatten().collect()
}

/// How a run ended, as both sides report it: why it kept the generation, and what it left, by path and why.
#[derive(Debug, PartialEq)]
enum Ended {
    Freed,
    Partial(BTreeSet<(String, LeftKind)>),
    Kept(&'static str),
    Missing,
}

/// The model's report. The memory backend keeps no directories, so a directory the walk could not remove, such as `d`
/// while `d/c` is left, has no counterpart there; `None` is the root.
fn model_ended(outcome: Outcome, left: &BTreeSet<(Option<Name>, LeftKind)>) -> Ended {
    match outcome {
        Outcome::Freed => Ended::Freed,
        Outcome::Partial { .. } => Ended::Partial(
            left.iter()
                .filter(|(name, _)| *name != Some(NAME_D))
                .map(|(name, why)| (name.map_or("", path_of).to_string(), *why))
                .collect(),
        ),
        Outcome::Kept(why) => Ended::Kept(match why {
            Kept::Held => "held",
            Kept::Moved => "moved",
            Kept::MovedOut => "moved out",
            Kept::IdentityMismatch => "identity mismatch",
            Kept::CapturedMeanwhile => "captured meanwhile",
            Kept::Unproven => "unproven",
        }),
        Outcome::Missing => Ended::Missing,
    }
}

fn engine_ended(disposition: &Disposition) -> Ended {
    match disposition {
        Disposition::Freed => Ended::Freed,
        Disposition::Partial { left } => {
            Ended::Partial(left.iter().map(|(path, why)| (path.clone(), LeftKind::from(*why))).collect())
        }
        Disposition::Kept(why) => Ended::Kept(match why {
            EngineKept::HeldBy => "held",
            EngineKept::HoldersUnknown => "holders unknown",
            EngineKept::Moved => "moved",
            EngineKept::MovedOut => "moved out",
            EngineKept::IdentityMismatch { .. } => "identity mismatch",
            EngineKept::CapturedMeanwhile => "captured meanwhile",
            EngineKept::RenameUnsupported => "rename unsupported",
            EngineKept::RenameDenied { .. } => "rename denied",
            EngineKept::PruneAreaUnsafe => "prune area unsafe",
            EngineKept::ChangeDivergent => "change divergent",
            EngineKept::Pending => "pending",
            EngineKept::Unproven(_) => "unproven",
        }),
        Disposition::Missing { .. } => Ended::Missing,
    }
}
