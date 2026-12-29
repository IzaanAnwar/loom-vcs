//! Model checks of the lane protocol. Each model is its own copy of the protocol's steps, deciding with the library's
//! `decide` functions, and explores every interleaving of those steps with kills, power cuts and the outside world. The
//! full protocol must hold every property; each weakened protocol, with one guard removed, must break one, which shows
//! the guard is needed. Example paths are replayed on the engine, so the copy is held to the code at those paths; run
//! control the replays do not reach is covered by the engine's own tests.

#[path = "lanes_engine/disk.rs"]
#[allow(dead_code)]
mod disk;
#[path = "lane_model/divergence.rs"]
mod divergence;
#[path = "lanes_engine/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "lane_model/ns.rs"]
mod ns;
#[cfg(all(unix, feature = "test-fault"))]
#[path = "lanes_engine/directory.rs"]
#[allow(dead_code)]
mod on_disk;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/prune/mod.rs"]
mod prune;
#[path = "lane_model/publish/mod.rs"]
mod publish;

use std::collections::BTreeSet;

use loom_vcs_core::lanes::engine::{PruneStep, Step as EngineStep};
use stateright::{Checker, Expectation, HasDiscoveries, Model as _, Path};

use self::progress::ProgressModel;
use self::prune::replay::{InMemory, World as PruneWorld};
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{Action, PublishModel, Scenario, Weakening, World};

const SCENARIOS: [Scenario; 3] = [Scenario::Create, Scenario::Update, Scenario::Archive];
/// Kills and power cuts per run. Two cover a cut during the recovery of an earlier cut.
const FAULTS: u8 = 2;

/// Kills, power cuts, two taken names, a plant, a save to the change and a write, in every order.
const FULL: PublishModel = PublishModel {
    scenario: Scenario::Update,
    weakening: Weakening::None,
    faults: FAULTS,
    takes: 2,
    plants: 1,
    replaces: 0,
    moves: 1,
    writes: 1,
    swaps: 0,
    abandon: false,
    cuts: true,
};

fn check(model: PublishModel) -> impl Checker<PublishModel> {
    measured(&format!("{model:?}"), || model.checker().threads(2).spawn_bfs().join())
}

/// The path the checker finds first to `property`. One thread, so the path is the same on every run: a replay expects
/// the engine to part from it at a named step. The search stops at the first find, so a property a removed guard breaks
/// early costs that much, not the whole state space.
fn path_to(model: PublishModel, property: &'static str) -> Path<World, Action> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}"))
}

/// Runs a checker and prints how many states it explored and how long that took, the measure its bounds are set by.
fn measured<M: stateright::Model, C: Checker<M>>(name: &str, run: impl FnOnce() -> C) -> C {
    let started = std::time::Instant::now();
    let checker = run();
    println!("{name}: {} states in {:.1?}", checker.unique_state_count(), started.elapsed());
    checker
}

/// Every safety property of `model` holds, and the checker reached each of `examples`.
fn holds(model: PublishModel, examples: &[&str]) {
    let checker = check(model);
    for property in model.properties() {
        match property.expectation {
            Expectation::Always => checker.assert_no_discovery(property.name),
            Expectation::Sometimes => assert!(
                !examples.contains(&property.name) || checker.discovery(property.name).is_some(),
                "{:?} not reached in {model:?}",
                property.name
            ),
            Expectation::Eventually => unreachable!("the publish model states no liveness property"),
        }
    }
}

#[test]
fn the_publish_protocol_holds_through_kills_power_cuts_and_foreign_entries() {
    for scenario in SCENARIOS {
        let model = PublishModel { scenario, weakening: Weakening::None, ..FULL };
        holds(model, &["recovers from a fault", "obstructed by a taken name"]);
    }
}

/// An archive of a copy whose create never published ends archived from each state the create can leave, with the
/// name free of loom's generations and every foreign entry where its maker put it. An entry planted in the slot the
/// create's rename left is a finding, and the archive still closes the copy.
#[test]
fn an_archive_closes_a_copy_whose_create_never_published() {
    let model = PublishModel { scenario: Scenario::ArchiveReserved, ..FULL };
    holds(model, &["recovers from a fault", "a reserved copy archived", "a finding, then the operation"]);
}

/// What stops a copy, a person may abandon: nothing loom did not make is moved or freed, no generation of loom's is
/// left where no prune frees it, and every byte written stays where a capture finds it.
#[test]
fn a_copy_a_person_abandons_keeps_every_foreign_entry_and_every_write() {
    for scenario in SCENARIOS {
        holds(PublishModel { scenario, abandon: true, faults: 1, ..FULL }, &["abandoned"]);
    }
}

/// Bounds the full model cannot afford, each in a model of its own with the outside world cut to what reaches it.
#[test]
fn the_publish_protocol_holds_at_the_bounds_of_each_case() {
    let quiet = PublishModel {
        scenario: Scenario::Update,
        weakening: Weakening::None,
        faults: 0,
        takes: 0,
        plants: 0,
        replaces: 0,
        moves: 0,
        writes: 0,
        swaps: 0,
        abandon: false,
        cuts: true,
    };
    let cases = [
        (PublishModel { moves: 3, faults: 1, ..quiet }, "three rebuilds"),
        (PublishModel { plants: 3, ..quiet }, "three collisions"),
        (PublishModel { scenario: Scenario::Create, plants: 3, ..quiet }, "three collisions"),
        (PublishModel { writes: 2, moves: 1, faults: 1, ..quiet }, "a write in both windows"),
        (PublishModel { replaces: 1, writes: 1, faults: 1, ..quiet }, "a build replaced before the act"),
        (PublishModel { swaps: 2, writes: 1, faults: 1, ..quiet }, "contended"),
    ];
    // One act of the outside world, which a person can clear; three plants, cleared too, are the collisions above.
    let cleared = SCENARIOS.into_iter().flat_map(|scenario| {
        let one = PublishModel { scenario, faults: FAULTS, moves: 1, writes: 1, ..quiet };
        [
            (PublishModel { takes: 1, ..one }, "obstructed by the outside world"),
            (PublishModel { plants: 1, ..one }, "recovers from a fault"),
        ]
    });
    for (model, example) in cases.into_iter().chain(cleared) {
        holds(model, &[example]);
    }
}

#[test]
fn each_publish_guard_removed_gives_a_counterexample() {
    let cases = [
        (Weakening::NoBuildFence, Scenario::Update, "honest"),
        (Weakening::NoBuildFence, Scenario::Create, "honest"),
        (Weakening::PendingAfterAct, Scenario::Update, "settles"),
        (Weakening::PendingAfterAct, Scenario::Create, "settles"),
        (Weakening::PendingAfterAct, Scenario::Archive, "settles"),
        (Weakening::NoFlushBeforeObserve, Scenario::Update, "settles"),
        (Weakening::NoFlushBeforeObserve, Scenario::Archive, "settles"),
        (Weakening::NoIdentityCheck, Scenario::Update, "settles"),
        (Weakening::NoIdentityCheck, Scenario::Archive, "settles"),
        (Weakening::NoNamedBuildRule, Scenario::Update, "one role"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept"),
        (Weakening::NoAbandonFence, Scenario::Update, "retired in place"),
        (Weakening::NoTargetCheck, Scenario::Update, "settles"),
        (Weakening::NoTargetCheck, Scenario::Create, "settles"),
        (Weakening::FindingsStop, Scenario::Update, "settles"),
    ];
    for (weakening, scenario, property) in cases {
        path_to(PublishModel { scenario, weakening, ..FULL }, property);
    }
    // An outside act excuses only what the run saw of it: a name taken before the run's last look, which the check
    // the weakening removes would have seen, never excuses a lane that settled with another entry at its name.
    let taken_before_the_look =
        PublishModel { weakening: Weakening::NoIdentityCheck, faults: 0, plants: 0, takes: 1, cuts: false, ..FULL };
    path_to(taken_before_the_look, "settles");
}

/// The path to each example, from models whose faults are kills only, run again through the engine: the model and
/// the engine agree on the lane record and the area after every step.
#[test]
fn the_engine_follows_the_model_on_each_example() {
    let quiet = PublishModel { faults: 0, takes: 0, plants: 0, replaces: 0, moves: 0, writes: 0, cuts: false, ..FULL };
    let cases = [
        (PublishModel { faults: 1, takes: 1, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { takes: 1, ..quiet }, "obstructed by a taken name"),
        (PublishModel { moves: 3, ..quiet }, "three rebuilds"),
        (PublishModel { plants: 3, ..quiet }, "three collisions"),
        (PublishModel { scenario: Scenario::Create, plants: 3, ..quiet }, "three collisions"),
        (PublishModel { writes: 2, moves: 1, ..quiet }, "a write in both windows"),
        (PublishModel { replaces: 1, ..quiet }, "a build replaced before the act"),
        (
            PublishModel { scenario: Scenario::Archive, faults: 1, takes: 1, plants: 1, ..quiet },
            "recovers from a fault",
        ),
        (PublishModel { scenario: Scenario::Create, faults: 1, plants: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { scenario: Scenario::Create, faults: 1, plants: 1, ..quiet }, "a finding, then the operation"),
        (PublishModel { swaps: 2, ..quiet }, "contended"),
        (PublishModel { takes: 1, abandon: true, ..quiet }, "abandoned"),
        (PublishModel { scenario: Scenario::Create, takes: 1, abandon: true, ..quiet }, "abandoned"),
    ];
    for (model, example) in cases {
        let path = path_to(model, example).into_vec();
        if let Err(divergence) = publish::replay(model.scenario, &path) {
            panic!("{:?}, {example:?}: {divergence:?}\n{}", model.scenario, publish::describe(&path));
        }
    }
}

/// A counterexample from a model with one guard removed does not replay: the engine keeps the guard, so the two agree
/// up to the step where the guard acts and part there, on what the guard protects.
#[test]
fn the_engine_does_not_follow_a_counterexample_of_a_removed_guard() {
    let cases = [
        (Weakening::NoTargetCheck, Scenario::Update, "settles", EngineStep::WritePending, "step"),
        // A name taken between the exchange and the check: both finish, and only the engine reports the name.
        (Weakening::NoIdentityCheck, Scenario::Update, "settles", EngineStep::WindowCapture, "outcome"),
        (Weakening::PendingAfterAct, Scenario::Create, "settles", EngineStep::Build, "step"),
        (Weakening::NoNamedBuildRule, Scenario::Update, "one role", EngineStep::Cleanup, "retired"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept", EngineStep::Cleanup, "retired"),
    ];
    let mut parted_elsewhere = vec![];
    for (weakening, scenario, property, step, field) in cases {
        let model = PublishModel { scenario, weakening, cuts: false, ..FULL };
        let path = path_to(model, property).into_vec();
        let divergence = publish::replay(scenario, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", publish::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
}

#[test]
fn the_publisher_lock_bounds_lost_compares() {
    ProgressModel { with_lock: true }.checker().spawn_bfs().join().assert_properties();
    let unlocked = ProgressModel { with_lock: false }.checker().spawn_bfs().join();
    assert!(unlocked.discovery("bounded retries").is_some());
}

const PRUNE_SCENARIOS: [PruneScenario; 4] =
    [PruneScenario::Names, PruneScenario::Writes, PruneScenario::Cut, PruneScenario::Unreadable];

fn prune(scenario: PruneScenario, weakening: PruneWeakening) -> impl Checker<PruneModel> {
    let model = PruneModel { scenario, weakening, replay: None };
    measured(&format!("{model:?}"), || model.checker().threads(2).spawn_bfs().join())
}

fn prune_until(scenario: PruneScenario, weakening: PruneWeakening, property: &'static str) -> impl Checker<PruneModel> {
    let model = PruneModel { scenario, weakening, replay: None };
    measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).threads(2).spawn_bfs().join()
    })
}

/// As `path_to`: one thread, so the path is the same on every run. It ends where the engine's step ends, so the
/// replay compares its last state.
fn prune_path_to(model: PruneModel, property: &'static str) -> Vec<(prune::State, Option<prune::Action>)> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    let mut path =
        found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}")).into_vec();
    model.run_to_a_step_boundary(&mut path);
    path
}

#[test]
fn a_prune_saves_before_it_removes_and_resumes_from_any_cut() {
    for scenario in PRUNE_SCENARIOS {
        prune(scenario, PruneWeakening::None).assert_properties();
    }
}

#[test]
fn each_prune_guard_removed_gives_a_counterexample() {
    use PruneScenario::{Cut, Names, Writes};
    let cases = [
        (PruneWeakening::IdentityFromStat, Names, "the change holds only versions a file really held"),
        (PruneWeakening::NoReadCheck, Writes, "the change holds only versions a file really held"),
        (PruneWeakening::NoRacyRule, Writes, "late writes reach the change"),
        (PruneWeakening::NoCtimeCheck, Writes, "late writes reach the change"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost"),
        (PruneWeakening::NoContainment, Names, "contained"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back"),
        (PruneWeakening::NoMoveBack, Names, "foreign put back"),
        (PruneWeakening::NoHeldCheck, Writes, "nothing lost"),
        (PruneWeakening::NoMoveFence, Names, "record outlives generation"),
        (PruneWeakening::NoRootFence, Names, "record outlives generation"),
        (PruneWeakening::WholeAfterRemovalBegan, Writes, "no false deletion"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion"),
        (PruneWeakening::NoLaneSaveCheck, Writes, "no false deletion"),
        (PruneWeakening::NoCommitCheck, Writes, "no capture undone"),
        (PruneWeakening::FreeWithoutLease, Writes, "nothing lost"),
        (PruneWeakening::FreeOnContentMismatch, Writes, "nothing lost"),
        (PruneWeakening::FreeWithNoRecord, Writes, "nothing lost"),
        (PruneWeakening::SetAsideBeforeRecordFlushed, Names, "set aside with a record"),
        (PruneWeakening::RecordBeforeFreeingSync, Cut, "set aside with a record"),
        (PruneWeakening::FreeOnSharedVolume, Writes, "nothing lost"),
    ];
    for (weakening, scenario, property) in cases {
        let checker = prune_until(scenario, weakening, property);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}

/// "stranded kept" can fail: a run that clears the prune area of entries no record names breaks it. This adds a
/// behaviour rather than removing a guard. The guards that keep stranded entries (Locate finding a generation by
/// identity, and RemoveRoot's fresh names and emptiness check) cannot be weakened into a counterexample in these
/// scenarios; the engine test `something_else_a_stopped_run_moved_is_reported_by_the_next_run_and_never_touched` is
/// their proof.
#[test]
fn stranded_kept_is_live() {
    let checker = prune_until(PruneScenario::Names, PruneWeakening::ClearsPruneArea, "stranded kept");
    assert!(checker.discovery("stranded kept").is_some(), "clearing the prune area kept every stranded entry");
}

/// The walk's check of what the commit saved is a guard of its own: under a backup that misses a carried file, that
/// file is left as not saved and nothing is lost.
#[test]
fn a_file_a_backup_missed_is_left_and_nothing_is_lost() {
    let checker = prune(PruneScenario::Writes, PruneWeakening::CarriedNotBackedUp);
    assert!(checker.discovery("nothing lost").is_none(), "a file nothing saved holds was removed");
    assert!(checker.discovery("not saved left").is_some(), "the walk never met a file the backup missed");
}

/// Examples the replay mode reaches on every backend.
const PRUNE_EXAMPLES: [(PruneScenario, &str); 19] = {
    use PruneScenario::{Cut, Names, Unreadable, Writes};
    [
        (Names, "freed"),
        (Names, "moved back"),
        (Names, "stranded reported"),
        (Names, "missing"),
        (Names, "generation stranded by a kill"),
        (Names, "moved out kept"),
        (Names, "plant saved"),
        (Names, "not empty left"),
        (Names, "unknown identity left"),
        (Writes, "unstable left"),
        (Writes, "changed after capture left"),
        (Writes, "lane capture during walk"),
        (Writes, "captured meanwhile"),
        (Writes, "ignored backed up"),
        (Writes, "carried backed up"),
        (Writes, "cache removed"),
        (Writes, "held kept"),
        (Cut, "resumed after removal began"),
        (Unreadable, "unreadable left"),
    ]
};

/// The path to each example, from the replay mode that keeps to what `W`'s backend can do, run again through the
/// engine's stepped prune over that backend: the model and the engine agree on the record, the generation's place and
/// files, and the change, wherever they meet.
fn the_engine_follows<W: PruneWorld>(examples: &[(PruneScenario, &'static str)]) {
    for &(scenario, example) in examples {
        let model = PruneModel { scenario, weakening: PruneWeakening::None, replay: Some(W::BACKEND) };
        let path = prune_path_to(model, example);
        if let Err(divergence) = prune::replay::replay::<W>(scenario, &path) {
            panic!("{scenario:?}, {example:?}: {divergence:?}\n{}", prune::replay::describe(&path));
        }
    }
}

/// Examples only real directories reach: a swap or a write between the walk's check of a file and its unlink, a swap
/// of the root between its check and its removal, a file written too recently to read, and a kill between a move into
/// the prune area and the check of what it moved.
#[cfg(all(unix, feature = "test-fault"))]
const DISK_EXAMPLES: [(PruneScenario, &str); 5] = {
    use PruneScenario::{Names, Writes};
    [
        (Names, "swap in the gap"),
        (Names, "root swap in the gap"),
        (Writes, "write in the gap"),
        (Writes, "racy left"),
        (Names, "stranded by a kill listed"),
    ]
};

/// The memory backend has no swap at a path or granule, no hook inside the walk's removal and kills only between
/// steps, so of the examples it reaches neither those above nor a mount's or a swap before a directory's open.
#[test]
fn the_engine_follows_the_prune_model_on_each_example() {
    the_engine_follows::<InMemory>(&PRUNE_EXAMPLES);
}

#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn the_engine_on_real_directories_follows_the_prune_model_on_each_example() {
    the_engine_follows::<prune::replay::OnDisk>(&PRUNE_EXAMPLES);
    the_engine_follows::<prune::replay::OnDisk>(&DISK_EXAMPLES);
}

/// A removed guard, the property its counterexample breaks, and where the engine, which keeps the guard, parts from
/// that counterexample: the step that ran last and the field the two hold differently.
type Parting = (PruneWeakening, PruneScenario, &'static str, PruneStep, &'static str);

/// A counterexample of a removed guard, from the replay mode that keeps to what `W`'s backend can do, does not replay:
/// the engine keeps the guard, so the two agree up to the step where the guard acts and part there, on what the guard
/// protects.
fn the_engine_parts<W: PruneWorld>(cases: &[Parting]) {
    let mut parted_elsewhere = vec![];
    for &(weakening, scenario, property, step, field) in cases {
        let path = prune_path_to(PruneModel { scenario, weakening, replay: Some(W::BACKEND) }, property);
        let divergence = prune::replay::replay::<W>(scenario, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", prune::replay::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
}

#[test]
fn the_engine_parts_from_a_prune_counterexample_where_the_guard_acts() {
    use PruneScenario::{Names, Writes};
    the_engine_parts::<InMemory>(&[
        (PruneWeakening::NoCommitCheck, Writes, "no capture undone", PruneStep::Commit, "step"),
        (PruneWeakening::NoReadCheck, Writes, "late writes reach the change", PruneStep::Commit, "backups"),
        (PruneWeakening::NoCtimeCheck, Writes, "late writes reach the change", PruneStep::Remove, "step"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back", PruneStep::Move, "step"),
        (PruneWeakening::NoMoveBack, Names, "foreign put back", PruneStep::Move, "foreign"),
        (PruneWeakening::NoHeldCheck, Writes, "nothing lost", PruneStep::Commit, "backups"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion", PruneStep::Remove, "change"),
    ]);
}

/// The guard beside each example only real directories reach: the racy rule, which keeps a file written too recently
/// to read; the ctime check, which keeps a file written after its read but before the walk's check, the step before
/// the gap; the capture set, which keeps what loom never read; and the prune area left alone, which keeps what a killed
/// run stranded there.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn the_engine_on_real_directories_parts_from_a_prune_counterexample_where_the_guard_acts() {
    use PruneScenario::{Names, Writes};
    the_engine_parts::<prune::replay::OnDisk>(&[
        (PruneWeakening::NoRacyRule, Writes, "late writes reach the change", PruneStep::Commit, "backups"),
        (PruneWeakening::NoCtimeCheck, Writes, "late writes reach the change", PruneStep::Remove, "step"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::ClearsPruneArea, Names, "stranded kept", PruneStep::Look, "foreign"),
    ]);
}
