//! A copy's save journal in memory: the file journal's rules, with nothing to tear.

use std::cell::RefCell;
use std::rc::Rc;

use crate::Result;
use crate::lanes::dirty::Dirty;
use crate::lanes::journal::{Journal, Open};

/// The open entries, numbered as the file journal numbers them.
#[derive(Default)]
pub(super) struct Entries {
    last: u64,
    open: Vec<(u64, Dirty)>,
}

/// One copy's journal; every handle to it sees the same entries.
pub(super) struct MemoryJournal(pub(super) Rc<RefCell<Entries>>);

impl Journal for MemoryJournal {
    fn append(&mut self, dirty: &Dirty) -> Result<()> {
        if dirty.is_nothing() || self.open()?.dirty.covers(dirty) {
            return Ok(());
        }
        let mut entries = self.0.borrow_mut();
        entries.last += 1;
        let number = entries.last;
        entries.open.push((number, dirty.clone()));
        Ok(())
    }

    fn open(&mut self) -> Result<Open> {
        let entries = self.0.borrow();
        let dirty = entries.open.iter().fold(Dirty::nothing(), |all, (_, dirty)| all.with(dirty));
        Ok(Open { dirty, through: entries.open.last().map_or(0, |(number, _)| *number) })
    }

    fn clear_through(&mut self, through: u64) -> Result<()> {
        self.0.borrow_mut().open.retain(|(number, _)| *number > through);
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
        journal.clear_through(read.through).unwrap();
        assert_eq!(journal.open().unwrap().dirty, a);
    }
}
