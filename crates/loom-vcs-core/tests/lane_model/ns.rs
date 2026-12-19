//! Names on a journaled volume, as a power cut sees them.
//!
//! APFS and ext4 commit metadata changes to one journal in order, and any fsync commits everything before it. So after
//! a power cut the names are the last committed state plus some prefix of the changes made since: never a later change
//! without an earlier one. A rename or exchange is one journal entry, so it is never seen half done.

use std::collections::BTreeMap;

/// A generation number, or a foreign entry's number.
pub type Num = u8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Entry {
    Gen(Num),
    Foreign(Num),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Place {
    /// The copy's name.
    Name,
    Slot(Num),
    Reclaim(Num),
    /// Wherever a foreign process moved something to, one place per move.
    Away(Num),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
    Make(Place, Entry),
    Remove(Place),
    Rename { from: Place, to: Place },
    Exchange(Place, Place),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Names {
    committed: BTreeMap<Place, Entry>,
    journal: Vec<Op>,
}

impl Names {
    pub fn with(entries: &[(Place, Entry)]) -> Self {
        Self { committed: entries.iter().copied().collect(), journal: vec![] }
    }

    pub fn now(&self) -> BTreeMap<Place, Entry> {
        let mut names = self.committed.clone();
        for op in &self.journal {
            apply(&mut names, *op);
        }
        names
    }

    pub fn at(&self, place: Place) -> Option<Entry> {
        self.now().get(&place).copied()
    }

    pub fn place_of(&self, entry: Entry) -> Option<Place> {
        self.now().into_iter().find(|(_, e)| *e == entry).map(|(p, _)| p)
    }

    /// Makes an entry; fails if the place is taken.
    pub fn make(&mut self, place: Place, entry: Entry) -> bool {
        self.push(Op::Make(place, entry), |n| !n.contains_key(&place))
    }

    pub fn remove(&mut self, place: Place) -> bool {
        self.push(Op::Remove(place), |n| n.contains_key(&place))
    }

    /// A rename that never replaces: it fails if the source is missing or the destination is taken.
    pub fn rename(&mut self, from: Place, to: Place) -> bool {
        self.push(Op::Rename { from, to }, |n| n.contains_key(&from) && !n.contains_key(&to))
    }

    /// An atomic exchange of two names; it fails unless both exist.
    pub fn exchange(&mut self, a: Place, b: Place) -> bool {
        self.push(Op::Exchange(a, b), |n| n.contains_key(&a) && n.contains_key(&b))
    }

    /// An fsync: everything so far is committed.
    pub fn commit(&mut self) {
        self.committed = self.now();
        self.journal.clear();
    }

    /// How many uncommitted changes a power cut may keep: any number from none to all.
    pub fn uncommitted(&self) -> usize {
        self.journal.len()
    }

    /// A power cut that keeps the first `kept` uncommitted changes.
    pub fn cut(&mut self, kept: usize) {
        self.journal.truncate(kept);
        self.commit();
    }

    fn push(&mut self, op: Op, allowed: impl Fn(&BTreeMap<Place, Entry>) -> bool) -> bool {
        let ok = allowed(&self.now());
        if ok {
            self.journal.push(op);
        }
        ok
    }
}

fn apply(names: &mut BTreeMap<Place, Entry>, op: Op) {
    match op {
        Op::Make(place, entry) => {
            names.insert(place, entry);
        }
        Op::Remove(place) => {
            names.remove(&place);
        }
        Op::Rename { from, to } => {
            let entry = names.remove(&from).expect("checked when pushed");
            names.insert(to, entry);
        }
        Op::Exchange(a, b) => {
            let (ea, eb) = (names[&a], names[&b]);
            names.insert(a, eb);
            names.insert(b, ea);
        }
    }
}
