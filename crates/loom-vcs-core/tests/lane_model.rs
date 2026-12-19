//! The model checker's proof of the lane protocol. Each model explores every interleaving of the protocol's steps with
//! kills, power cuts and the outside world. The full protocol must hold every property; each weakened protocol, with
//! one guard removed, must break one, which shows the guard is needed.

#[path = "lane_model/ns.rs"]
mod ns;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/prune/mod.rs"]
mod prune;
#[path = "lane_model/publish/mod.rs"]
mod publish;
#[path = "lane_model/reclaim/mod.rs"]
mod reclaim;

use stateright::{Checker, Model as _};

use self::progress::ProgressModel;
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{PublishModel, Scenario, Weakening};
use self::reclaim::{Holder, Platform, ReclaimModel, Weakening as ReclaimWeakening};

const SCENARIOS: [Scenario; 3] = [Scenario::Create, Scenario::Update, Scenario::Archive];
/// Kills and power cuts per run. Two cover a cut during the recovery of an earlier cut.
const FAULTS: u8 = 2;

fn publish(scenario: Scenario, weakening: Weakening) -> impl Checker<PublishModel> {
    PublishModel { scenario, weakening, faults: FAULTS, takes: 2, plants: 1, moves: 1 }
        .checker()
        .threads(2)
        .spawn_bfs()
        .join()
}

fn reclaim(holder: Holder, platform: Platform, weakening: ReclaimWeakening) -> impl Checker<ReclaimModel> {
    ReclaimModel { holder, platform, weakening, faults: FAULTS }.checker().threads(2).spawn_bfs().join()
}

#[test]
fn the_publish_protocol_holds_through_kills_power_cuts_and_foreign_entries() {
    for scenario in SCENARIOS {
        publish(scenario, Weakening::None).assert_properties();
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
        (Weakening::NoNamedBuildRule, Scenario::Update, "settles"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept"),
        (Weakening::NoTargetCheck, Scenario::Update, "settles"),
        (Weakening::NoTargetCheck, Scenario::Create, "settles"),
    ];
    for (weakening, scenario, property) in cases {
        let checker = publish(scenario, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}

const HOLDERS: [Holder; 3] = [Holder::Descriptors, Holder::Unseen, Holder::Mount];
const PLATFORMS: [Platform; 2] = [Platform::Boot, Platform::Lease];

/// Processes end with their boot and write leases exclude writers, so a generation only processes held is reclaimed
/// without losing a byte, on either proof. A mount made from the generation's old path survives reboots, so that
/// generation is kept, whole, in its slot.
#[test]
fn a_retired_generation_is_reclaimed_without_losing_a_byte_and_kept_while_a_mount_exposes_it() {
    for holder in HOLDERS {
        for platform in PLATFORMS {
            let checker = reclaim(holder, platform, ReclaimWeakening::None);
            checker.assert_properties();
        }
    }
}

#[test]
fn each_reclaim_guard_removed_gives_a_counterexample() {
    use Platform::{Boot, Lease};
    let cases = [
        (ReclaimWeakening::NoFinalCapture, Holder::Descriptors, Boot, "nothing lost"),
        (ReclaimWeakening::NoUnlinkingMark, Holder::Descriptors, Boot, "no false deletion"),
        (ReclaimWeakening::NoMountCheck, Holder::Mount, Boot, "nothing lost"),
        (ReclaimWeakening::NoRenameFlush, Holder::Descriptors, Boot, "settles"),
        (ReclaimWeakening::NoRemoveFence, Holder::Descriptors, Boot, "settles"),
        (ReclaimWeakening::NoExclusion, Holder::Unseen, Lease, "nothing lost"),
        (ReclaimWeakening::BootOfBuild, Holder::Unseen, Boot, "nothing lost"),
        (ReclaimWeakening::NoIdentityCheck, Holder::Descriptors, Boot, "foreign kept"),
    ];
    for (weakening, holder, platform, property) in cases {
        let checker = reclaim(holder, platform, weakening);
        assert!(
            checker.discovery(property).is_some(),
            "{weakening:?} with {holder:?} on {platform:?} kept {property:?}"
        );
    }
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
    PruneModel { scenario, weakening }.checker().threads(2).spawn_bfs().join()
}

#[test]
fn a_prune_saves_before_it_removes_and_resumes_from_any_cut() {
    for scenario in PRUNE_SCENARIOS {
        prune(scenario, PruneWeakening::None).assert_properties();
    }
}

#[test]
fn each_prune_guard_removed_gives_a_counterexample() {
    use PruneScenario::{Names, Writes};
    let cases = [
        (PruneWeakening::IdentityFromStat, Names, "nothing lost"),
        (PruneWeakening::NoReadCheck, Writes, "nothing lost"),
        (PruneWeakening::NoRacyRule, Writes, "nothing lost"),
        (PruneWeakening::NoCtimeCheck, Writes, "nothing lost"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost"),
        (PruneWeakening::NoContainment, Names, "contained"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back"),
        (PruneWeakening::NoMoveFence, Names, "record outlives generation"),
        (PruneWeakening::NoRootFence, Names, "record outlives generation"),
        (PruneWeakening::WholeAfterRemovalBegan, Writes, "no false deletion"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion"),
    ];
    for (weakening, scenario, property) in cases {
        let checker = prune(scenario, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}
