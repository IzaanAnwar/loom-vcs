//! Whether a state settles: once faults, writes and plants stop and every process ends (on the boot route, by a clean
//! reboot), a few more reclaims leave the generation freed, or kept for a reason that lasts.

use super::steps::{self, Step};
use super::{Holder, PLANTED, Platform, R, ReclaimModel, State, Weakening};
use crate::ns::{Entry, Place};

/// Reclaims after the world goes quiet. One finishes what an earlier attempt left; one more covers a rename back.
const ATTEMPTS: usize = 3;
/// More steps than any one attempt takes.
const STEPS: usize = 16;

impl ReclaimModel {
    pub(super) fn settles(&self, s: &State) -> bool {
        let mut t = s.clone();
        (t.faults_left, t.writes_left, t.plants_left, t.window_captures_left) = (0, 0, 0, 0);
        self.run(&mut t);
        if t.live {
            self.retire(&mut t);
        }
        if matches!(t.holder, Some(Holder::Descriptors | Holder::Unseen)) {
            t.holder = None;
        }
        // On the boot route only a reboot proves that every process ended: a clean one, which loses nothing.
        if self.platform == Platform::Boot {
            t.names.commit();
            t.boot += 1;
        }
        for _ in 0..ATTEMPTS {
            if t.retired.is_none() {
                break;
            }
            t.process = Some(Step::Observe);
            self.run(&mut t);
        }
        freed(&t) || (self.lasting_reason(&t) && kept_whole(&t))
    }

    fn run(&self, t: &mut State) {
        for _ in 0..STEPS {
            if t.process.is_none() {
                return;
            }
            self.step(t);
        }
        steps::stop_excluding(t);
        t.process = None;
    }

    /// A mount that exposes the generation, or an entry loom did not make at its reclaim path.
    fn lasting_reason(&self, t: &State) -> bool {
        let mounted = t.holder == Some(Holder::Mount) && self.weakening != Weakening::NoMountCheck;
        mounted || t.names.at(Place::Reclaim(R)) == Some(Entry::Foreign(PLANTED))
    }
}

fn freed(t: &State) -> bool {
    t.retired.is_none() && t.files.iter().all(Option::is_none) && t.names.place_of(Entry::Gen(R)).is_none()
}

/// Kept unmarked, whole, in its slot or in `reclaim/`, where the next reclaim finds it.
fn kept_whole(t: &State) -> bool {
    let unmarked = t.retired.is_some_and(|(_, unlinking)| !unlinking);
    let placed = matches!(t.names.place_of(Entry::Gen(R)), Some(Place::Slot(R) | Place::Reclaim(R)));
    unmarked && placed && t.files.iter().all(Option::is_some)
}
