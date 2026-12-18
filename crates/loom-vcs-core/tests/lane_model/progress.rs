//! The model of two copies saving into one history at once.
//!
//! A save reads the head, rebuilds its operation on it, and publishes only if the head has not moved (compare and
//! swap). A save that loses three compares takes the publisher lock and holds it across its rebuild, so no other
//! publish can move the head under it.
//!
//! Property `bounded retries`: no save loses more than three compares in a row (L1 for transactions).

use stateright::{Model, Property};

/// Compares a save may lose before it takes the publisher lock.
pub const LOST_BEFORE_LOCK: u8 = 3;
const SAVERS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum At {
    Read,
    Publish { base: u8 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    head: u8,
    lock: Option<usize>,
    at: [At; SAVERS],
    lost: [u8; SAVERS],
    saves_left: [u8; SAVERS],
}

#[derive(Clone, Copy, Debug)]
pub struct ProgressModel {
    pub with_lock: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Action(usize);

impl Model for ProgressModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State { head: 0, lock: None, at: [At::Read; SAVERS], lost: [0; SAVERS], saves_left: [1, 6] }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        for saver in 0..SAVERS {
            let blocked = s.lock.is_some_and(|holder| holder != saver);
            let waits_for_lock = self.with_lock && s.lost[saver] >= LOST_BEFORE_LOCK && s.at[saver] == At::Read;
            let publishing = matches!(s.at[saver], At::Publish { .. });
            if s.saves_left[saver] > 0 && !(blocked && (publishing || waits_for_lock)) {
                actions.push(Action(saver));
            }
        }
    }

    fn next_state(&self, last: &State, Action(saver): Action) -> Option<State> {
        let mut s = last.clone();
        match s.at[saver] {
            At::Read => {
                if self.with_lock && s.lost[saver] >= LOST_BEFORE_LOCK {
                    s.lock = Some(saver);
                }
                s.at[saver] = At::Publish { base: s.head };
            }
            At::Publish { base } if base == s.head => {
                s.head += 1;
                s.lost[saver] = 0;
                s.saves_left[saver] -= 1;
                s.lock = s.lock.filter(|holder| *holder != saver);
                s.at[saver] = At::Read;
            }
            At::Publish { .. } => {
                s.lost[saver] += 1;
                s.at[saver] = At::Read;
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![Property::always("bounded retries", |_, s: &State| s.lost.iter().all(|lost| *lost <= LOST_BEFORE_LOCK))]
    }
}
