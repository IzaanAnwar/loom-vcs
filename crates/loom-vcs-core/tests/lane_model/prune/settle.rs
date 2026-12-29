//! Whether a state settles: once interference stops, the current run and a few more clear the record and free what
//! was set aside, or leave only entries that stay until a person acts, each named in the report. A volume another
//! machine can write keeps everything until a person moves the copies, and every report says so.

use super::run::Run;
use super::{Outcome, PruneModel, State};

/// Runs after the world goes quiet: one finishes what a cut left, one saves what changed since, one more removes it,
/// one backs up what changed in the freeing area, and one more frees it.
const RUNS: usize = 5;
/// More steps than any one run takes.
const STEPS: usize = 64;

impl PruneModel {
    pub(super) fn settles(&self, s: &State) -> bool {
        let mut t = s.clone();
        (t.events_left, t.ticks_left, t.cuts_left, t.kills_left) = (0, 0, 0, 0);
        // Holders are processes, which end once the world goes quiet.
        (t.held, t.hidden, t.remote) = (false, false, false);
        while t.lane.is_some() {
            super::world::lane_step(&mut t, self.weakening);
        }
        if !self.finish(&mut t) {
            return false;
        }
        for _ in 0..RUNS {
            if t.record.is_none() && !super::waiting(&t) {
                break;
            }
            // Time passes between runs, so a file written in the granule of an earlier read is no longer recent.
            t.clock += 1;
            t.runs += 1;
            t.run = Some(Run::start(t.shared));
            if !self.finish(&mut t) {
                return false;
            }
        }
        if t.shared && self.weakening != super::Weakening::FreeOnSharedVolume {
            return t.record.is_none() || t.last == Some(Outcome::Kept(super::Kept::Unproven));
        }
        (t.record.is_none() || t.last == Some(Outcome::Partial { lasting: true })) && !super::waiting(&t)
    }

    /// Runs the current run to its end; false if it does not end.
    fn finish(&self, t: &mut State) -> bool {
        for _ in 0..STEPS {
            if t.run.is_none() {
                return true;
            }
            self.step(t);
        }
        t.run.is_none()
    }
}
