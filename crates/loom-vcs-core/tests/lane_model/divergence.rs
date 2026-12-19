//! Where an engine replaying a model's path first parted from it. A divergence is a finding, kept apart from a fault of
//! the harness, which panics.

use std::fmt::Debug;

#[derive(Debug, PartialEq, Eq)]
pub struct Divergence<S> {
    /// The path's action being replayed.
    pub action: usize,
    /// The engine step that ran last.
    pub step: Option<S>,
    /// What the two hold differently.
    pub field: &'static str,
    pub model: String,
    pub engine: String,
}

/// `Ok` while the model and the engine hold the same.
pub fn agree<S, T: PartialEq + Debug>(
    action: usize,
    step: Option<S>,
    field: &'static str,
    model: T,
    engine: T,
) -> Result<(), Divergence<S>> {
    if model == engine {
        return Ok(());
    }
    Err(Divergence { action, step, field, model: format!("{model:?}"), engine: format!("{engine:?}") })
}
