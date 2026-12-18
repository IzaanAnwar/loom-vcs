//! The model checker's proof of the lane protocol. Each model explores every interleaving of the protocol's steps with
//! kills, power cuts and the outside world. The full protocol must hold every property; each weakened protocol, with
//! one guard removed, must break one, which shows the guard is needed.

#[path = "lane_model/ns.rs"]
mod ns;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/publish/mod.rs"]
mod publish;
#[path = "lane_model/reclaim.rs"]
mod reclaim;

use stateright::{Checker, Model as _};

use self::progress::ProgressModel;
use self::publish::{PublishModel, Scenario, Weakening};
use self::reclaim::{Holder, ReclaimModel, Weakening as ReclaimWeakening};

const SCENARIOS: [Scenario; 3] = [Scenario::Create, Scenario::Update, Scenario::Archive];
/// Kills and power cuts per run. Two cover a cut during the recovery of an earlier cut.
const FAULTS: u8 = 2;

fn publish(scenario: Scenario, weakening: Weakening) -> impl Checker<PublishModel> {
    PublishModel { scenario, weakening, faults: FAULTS, takes: 1, plants: 1 }.checker().threads(2).spawn_bfs().join()
}

fn reclaim(holder: Holder, weakening: ReclaimWeakening) -> impl Checker<ReclaimModel> {
    ReclaimModel { holder, weakening, faults: FAULTS }.checker().threads(2).spawn_bfs().join()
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
    ];
    for (weakening, scenario, property) in cases {
        let checker = publish(scenario, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}

/// A process holding descriptors dies with its boot, so its generation is reclaimed after a reboot. A mount made
/// from the generation's old path survives reboots, so that generation is kept.
#[test]
fn a_retired_generation_is_reclaimed_without_losing_a_byte_and_kept_while_a_mount_exposes_it() {
    for (holder, reclaimable) in [(Holder::Descriptors, true), (Holder::Mount, false)] {
        let checker = reclaim(holder, ReclaimWeakening::None);
        checker.assert_no_discovery("nothing lost");
        checker.assert_no_discovery("no false deletion");
        assert_eq!(checker.discovery("reclaimed").is_some(), reclaimable, "{holder:?}");
    }
}

#[test]
fn each_reclaim_guard_removed_gives_a_counterexample() {
    let cases = [
        (ReclaimWeakening::NoFinalCapture, Holder::Descriptors, "nothing lost"),
        (ReclaimWeakening::NoUnlinkingMark, Holder::Descriptors, "no false deletion"),
        (ReclaimWeakening::NoMountCheck, Holder::Mount, "nothing lost"),
    ];
    for (weakening, holder, property) in cases {
        let checker = reclaim(holder, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} with {holder:?} kept {property:?}");
    }
}

#[test]
fn the_publisher_lock_bounds_lost_compares() {
    ProgressModel { with_lock: true }.checker().spawn_bfs().join().assert_properties();
    let unlocked = ProgressModel { with_lock: false }.checker().spawn_bfs().join();
    assert!(unlocked.discovery("bounded retries").is_some());
}
