//! A copy's save journal in memory: the file journal's rules, with nothing to tear.

use std::cell::RefCell;
use std::rc::Rc;

use crate::Result;
use crate::lanes::dirty::Dirty;
use crate::lanes::journal::{Journal, OpenEntries, Through};

/// The open entries, numbered as the file journal numbers them, and the number the next one takes.
#[derive(Default)]
pub(super) struct Entries {
    next: u64,
    open: Vec<(u64, Dirty)>,
}

impl Entries {
    /// What a journal that was never made reads as: anything may have changed.
    pub(super) fn lost() -> Self {
        Self { next: 1, open: vec![(0, Dirty::Unknown)] }
    }
}

/// One copy's journal; every handle to it sees the same entries.
pub(super) struct MemoryJournal(pub(super) Rc<RefCell<Entries>>);

impl Journal for MemoryJournal {
    fn append(&mut self, dirty: &Dirty) -> Result<()> {
        if dirty.is_nothing() {
            return Ok(());
        }
        let mut entries = self.0.borrow_mut();
        let number = entries.next;
        entries.next += 1;
        entries.open.push((number, dirty.clone()));
        Ok(())
    }

    fn open(&mut self) -> Result<OpenEntries> {
        let entries = self.0.borrow();
        let dirty = entries.open.iter().fold(Dirty::nothing(), |all, (_, dirty)| all.with(dirty));
        Ok(OpenEntries {
            dirty,
            through: Through { journal: Some(0), below: entries.next, marks: vec![], marks_lost: false },
        })
    }

    fn clear_through(&mut self, through: &Through) -> Result<()> {
        self.0.borrow_mut().open.retain(|(number, _)| *number >= through.below);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::dirty::Touched;
    use crate::lanes::ids::GenId;

    /// As in the file journal: a path appended again after a save read it stays open after that save clears.
    #[test]
    fn a_path_appended_again_after_a_save_read_it_stays_open_after_that_save_clears() {
        let mut journal = MemoryJournal(Rc::default());
        let a = Dirty::Paths([Touched { generation: GenId(1), path: "a.txt".into() }].into());
        journal.append(&a).unwrap();
        let read = journal.open().unwrap();
        journal.append(&a).unwrap();
        journal.clear_through(&read.through).unwrap();
        assert_eq!(journal.open().unwrap().dirty, a);
    }
}
