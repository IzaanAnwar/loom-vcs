//! Replays of the lane models' paths. Each example path a model reaches is run again on the engine, on both histories,
//! and the journal model's on a real file journal, so each model is held to the code at those paths; a counterexample
//! of a removed guard does not replay, since the code keeps the guard. The models themselves are checked in
//! `model_check`; run control the replays do not reach is covered by the engine's own tests.

// The journal's cases serve its replay, built with `test-fault`.
#[path = "lane_model/cases.rs"]
#[cfg_attr(not(feature = "test-fault"), allow(dead_code))]
mod cases;
#[path = "lane_model/divergence.rs"]
mod divergence;
#[path = "lanes_engine/fixture.rs"]
#[allow(dead_code)]
mod fixture;
// Guards and cases that only the model checks construct are unused here.
#[path = "lane_model/journal.rs"]
#[allow(dead_code)]
mod journal;
#[path = "lane_model/ns.rs"]
mod ns;
#[path = "lane_model/prune/mod.rs"]
#[allow(dead_code)]
mod prune;
#[path = "lane_model/publish/mod.rs"]
#[allow(dead_code)]
mod publish;

use std::collections::BTreeSet;

use loom_vcs_core::lanes::engine::{PruneStep, Step as EngineStep};
use stateright::{Checker as _, HasDiscoveries, Model as _};

use self::cases::{FULL, measured, path_to};
#[cfg(feature = "test-fault")]
use self::cases::{JOURNAL_EXAMPLES, JOURNAL_WEAKENINGS, OWED, journal_model, journal_path_to};
use self::fixture::TestHistory;
#[cfg(feature = "test-fault")]
use self::journal::JournalModel;
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{PublishModel, Scenario, Weakening};

/// The path to each example, from models whose faults are kills only, run again through the engine: the model and
/// the engine agree on the lane record and the area after every step.
fn the_engine_follows_the_model_on_each_example<H: TestHistory>() {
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
        (PublishModel { scenario: Scenario::Save, faults: 1, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { scenario: Scenario::Save, takes: 1, ..quiet }, "obstructed by a taken name"),
        (PublishModel { scenario: Scenario::Create, faults: 1, plants: 1, ..quiet }, "a finding, then the operation"),
        (PublishModel { swaps: 2, ..quiet }, "contended"),
        (PublishModel { takes: 1, abandon: true, ..quiet }, "abandoned"),
        (PublishModel { scenario: Scenario::Create, takes: 1, abandon: true, ..quiet }, "abandoned"),
        (PublishModel { scenario: Scenario::SaveOverPending, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
    ];
    for (model, example) in cases {
        let path = path_to(model, example).into_vec();
        if let Err(divergence) = publish::replay::<H>(model, &path) {
            panic!("{:?}, {example:?}: {divergence:?}\n{}", model.scenario, publish::describe(&path));
        }
    }
}

/// A counterexample from a model with one guard removed does not replay: the engine keeps the guard, so the two agree
/// up to the step where the guard acts and part there, on what the guard protects.
fn the_engine_does_not_follow_a_counterexample_of_a_removed_guard<H: TestHistory>() {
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
        let divergence = publish::replay::<H>(model, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", publish::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
}

/// As `path_to`: one thread, so the path is the same on every run.
fn prune_path_to(model: PruneModel, property: &'static str) -> Vec<(prune::State, Option<prune::Action>)> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    let path = found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}"));
    path.into_vec()
}

/// The path to each example the replay mode reaches, run again through the engine's stepped prune over the memory
/// backend: the model and the engine agree on the record, the generation's place and files, and the change, wherever
/// they meet. The other examples are out of the replay mode's reach: the memory backend has no swap at a path, mount
/// or granule (the swaps in the gap, swapped before open, other mount, racy), no hook inside the walk's removal (a
/// write in the gap), and kills only between steps, never between a mistaken move and the move back (stranded by a
/// kill; the engine's own test stops it at that hook).
fn the_engine_follows_the_prune_model_on_each_example<H: TestHistory>() {
    use PruneScenario::{Cut, Names, Unreadable, Writes};
    let cases = [
        (Names, "freed"),
        (Names, "moved back"),
        (Names, "stranded reported"),
        (Names, "missing"),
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
    ];
    for (scenario, example) in cases {
        let model = PruneModel { scenario, weakening: PruneWeakening::None, replay: true };
        let path = prune_path_to(model, example);
        if let Err(divergence) = prune::replay::replay::<H>(scenario, &path) {
            panic!("{scenario:?}, {example:?}: {divergence:?}\n{}", prune::replay::describe(&path));
        }
    }
}

/// A counterexample of a removed guard, from the replay mode, does not replay: the engine keeps the guard, so the two
/// agree up to the step where the guard acts and part there, on what the guard protects.
fn the_engine_parts_from_a_prune_counterexample_where_the_guard_acts<H: TestHistory>() {
    use PruneScenario::{Names, Writes};
    let cases = [
        (PruneWeakening::NoCommitCheck, Writes, "no capture undone", PruneStep::Commit, "step"),
        (PruneWeakening::NoReadCheck, Writes, "nothing lost", PruneStep::Commit, "backups"),
        (PruneWeakening::NoCtimeCheck, Writes, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back", PruneStep::Move, "step"),
        (PruneWeakening::NoMoveBack, Names, "foreign put back", PruneStep::Move, "foreign"),
        (PruneWeakening::NoHeldCheck, Writes, "nothing lost", PruneStep::Commit, "backups"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion", PruneStep::Remove, "change"),
    ];
    let mut parted_elsewhere = vec![];
    for (weakening, scenario, property, step, field) in cases {
        let path = prune_path_to(PruneModel { scenario, weakening, replay: true }, property);
        let divergence = prune::replay::replay::<H>(scenario, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", prune::replay::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
}

crate::on_both_histories!(
    the_engine_follows_the_model_on_each_example,
    the_engine_does_not_follow_a_counterexample_of_a_removed_guard,
    the_engine_follows_the_prune_model_on_each_example,
    the_engine_parts_from_a_prune_counterexample_where_the_guard_acts,
);

/// The model's journal reads as the file journal does, and the property holds on what the file journal reads: on each
/// example path, and on no path a weakening breaks the property on, since the file journal keeps every guard.
#[cfg(feature = "test-fault")]
#[test]
fn the_journal_model_reads_as_the_file_journal_does() {
    for (example, modes) in JOURNAL_EXAMPLES {
        for mode in modes {
            let model = journal_model(*mode);
            let path = journal_path_to(model, example);
            journal::replay(&model, &path).unwrap_or_else(|parted| panic!("{example:?} {mode:?}: {parted}\n{path:#?}"));
        }
    }
    for (weakening, mode) in JOURNAL_WEAKENINGS {
        let model = JournalModel { weakening, ..journal_model(mode) };
        let path = journal_path_to(model, OWED);
        assert!(journal::replay(&model, &path).is_err(), "the file journal followed {weakening:?}:\n{path:#?}");
    }
}
