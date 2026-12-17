//! The operation context: who an operation acts for, set by the caller for the length of one call and read by the
//! store when it writes commits.
//!
//! jj's backend writes commits without a provenance argument, and some of those commits are made by jj itself (a
//! stack restacked inside a transaction). Every write therefore runs inside a context, and the store reads the
//! attributes from it, so restacked commits carry the same provenance as the one the caller wrote. A commit written
//! with no context set is a bug, and the store refuses it.
//!
//! The engine runs each call to completion on the calling thread, so the context is per thread.

use std::cell::RefCell;
use std::collections::BTreeMap;

/// The attributes an operation acts under (actor, person, device, work item, tool use, harness, entry point).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperationContext {
    pub attributes: BTreeMap<String, String>,
}

thread_local! {
    static CURRENT: RefCell<Option<OperationContext>> = const { RefCell::new(None) };
}

/// Restores the previous context when dropped.
#[must_use = "the context ends when this guard is dropped"]
pub struct ContextGuard {
    previous: Option<OperationContext>,
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with(|c| *c.borrow_mut() = previous);
    }
}

/// Sets the context for this thread until the guard is dropped.
pub fn enter(context: OperationContext) -> ContextGuard {
    let previous = CURRENT.with(|c| c.borrow_mut().replace(context));
    ContextGuard { previous }
}

/// The context set on this thread, if any.
pub fn current() -> Option<OperationContext> {
    CURRENT.with(|c| c.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(actor: &str) -> OperationContext {
        OperationContext { attributes: [("actor".to_string(), actor.to_string())].into() }
    }

    #[test]
    fn a_context_lasts_as_long_as_its_guard_and_nests() {
        assert_eq!(current(), None);
        {
            let _outer = enter(ctx("a"));
            assert_eq!(current(), Some(ctx("a")));
            {
                let _inner = enter(ctx("b"));
                assert_eq!(current(), Some(ctx("b")));
            }
            assert_eq!(current(), Some(ctx("a")));
        }
        assert_eq!(current(), None);
    }

    #[test]
    fn a_context_is_never_seen_by_another_thread() {
        let _guard = enter(ctx("a"));
        assert_eq!(std::thread::spawn(current).join().unwrap(), None);
    }
}
