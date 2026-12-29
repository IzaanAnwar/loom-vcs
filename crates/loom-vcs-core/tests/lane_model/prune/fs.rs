//! A volume as a prune sees it: objects with identities, and directories whose entries change in memory and reach
//! the disk only when that directory is flushed.
//!
//! A power cut keeps, for each directory on its own, either the entries it had at its last flush or the ones it had
//! in memory. That is weaker than any journaled file system promises, so a protocol that holds here holds there.
//! Objects are never reused: an identity names one object for the whole run.

use std::collections::BTreeMap;

pub type Obj = u8;
pub type Name = u8;

/// A file's bytes, in the two chunks a read takes one at a time.
pub type Bytes = (u8, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    File {
        bytes: Bytes,
        ctime: u8,
        readable: bool,
    },
    /// A directory; `mount` when it is the root of another file system.
    Dir {
        mount: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Node {
    pub kind: Kind,
    now: BTreeMap<Name, Obj>,
    durable: BTreeMap<Name, Obj>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Fs {
    nodes: Vec<Node>,
}

impl Fs {
    pub fn new() -> Self {
        Self { nodes: vec![] }
    }

    /// Makes an object and returns its identity.
    pub fn make(&mut self, kind: Kind) -> Obj {
        self.nodes.push(Node { kind, now: BTreeMap::new(), durable: BTreeMap::new() });
        Obj::try_from(self.nodes.len() - 1).expect("few objects")
    }

    pub fn kind(&self, obj: Obj) -> Kind {
        self.nodes[usize::from(obj)].kind
    }

    /// Every file and the bytes it holds.
    pub fn files(&self) -> impl Iterator<Item = (Obj, Bytes)> + '_ {
        self.nodes.iter().enumerate().filter_map(|(i, node)| match node.kind {
            Kind::File { bytes, .. } => Some((Obj::try_from(i).expect("few objects"), bytes)),
            Kind::Dir { .. } => None,
        })
    }

    pub fn kind_mut(&mut self, obj: Obj) -> &mut Kind {
        &mut self.nodes[usize::from(obj)].kind
    }

    pub fn at(&self, dir: Obj, name: Name) -> Option<Obj> {
        self.nodes[usize::from(dir)].now.get(&name).copied()
    }

    /// The names in a directory, as a full listing reads them.
    pub fn list(&self, dir: Obj) -> Vec<Name> {
        self.nodes[usize::from(dir)].now.keys().copied().collect()
    }

    pub fn is_empty_dir(&self, obj: Obj) -> bool {
        matches!(self.kind(obj), Kind::Dir { .. }) && self.nodes[usize::from(obj)].now.is_empty()
    }

    /// Whether `obj` is named in `dir`, in memory or on disk.
    pub fn named_anywhere_in(&self, dir: Obj, obj: Obj) -> bool {
        let node = &self.nodes[usize::from(dir)];
        node.now.values().chain(node.durable.values()).any(|o| *o == obj)
    }

    /// Whether `obj` has a name in any directory now.
    pub fn is_named(&self, obj: Obj) -> bool {
        self.nodes.iter().any(|node| node.now.values().any(|o| *o == obj))
    }

    pub fn name_of(&self, dir: Obj, obj: Obj) -> Option<Name> {
        self.nodes[usize::from(dir)].now.iter().find(|(_, o)| **o == obj).map(|(n, _)| *n)
    }

    /// Links an object at a free name; false when the name is taken.
    pub fn link(&mut self, dir: Obj, name: Name, obj: Obj) -> bool {
        let entries = &mut self.nodes[usize::from(dir)].now;
        if entries.contains_key(&name) {
            return false;
        }
        entries.insert(name, obj);
        true
    }

    pub fn unlink(&mut self, dir: Obj, name: Name) -> Option<Obj> {
        self.nodes[usize::from(dir)].now.remove(&name)
    }

    /// A rename that never replaces: false when the source is missing, the target taken, or the target inside the
    /// directory being moved.
    pub fn rename_exclusive(&mut self, from: (Obj, Name), to: (Obj, Name)) -> bool {
        let Some(obj) = self.at(from.0, from.1) else { return false };
        if self.at(to.0, to.1).is_some() || self.contains(obj, to.0) {
            return false;
        }
        self.unlink(from.0, from.1);
        self.link(to.0, to.1, obj)
    }

    /// An atomic exchange of two names; false unless both exist and neither would move into itself.
    pub fn exchange(&mut self, a: (Obj, Name), b: (Obj, Name)) -> bool {
        let (Some(x), Some(y)) = (self.at(a.0, a.1), self.at(b.0, b.1)) else { return false };
        if self.contains(x, b.0) || self.contains(y, a.0) {
            return false;
        }
        self.nodes[usize::from(a.0)].now.insert(a.1, y);
        self.nodes[usize::from(b.0)].now.insert(b.1, x);
        true
    }

    /// Whether `dir` is `top` or lies under it: a directory cannot be moved there.
    fn contains(&self, top: Obj, dir: Obj) -> bool {
        let mut stack = vec![top];
        while let Some(at) = stack.pop() {
            if at == dir {
                return true;
            }
            stack.extend(self.nodes[usize::from(at)].now.values().copied().filter(|o| *o != at));
        }
        false
    }

    pub fn fsync(&mut self, dir: Obj) {
        let node = &mut self.nodes[usize::from(dir)];
        node.durable = node.now.clone();
    }

    /// The directories whose entries in memory differ from those on disk: the ones a power cut can choose for.
    pub fn unflushed(&self) -> Vec<Obj> {
        (0..self.nodes.len())
            .filter(|i| self.nodes[*i].now != self.nodes[*i].durable)
            .map(|i| Obj::try_from(i).expect("few objects"))
            .collect()
    }

    /// A power cut: each unflushed directory whose bit is set in `kept_on_disk` goes back to its entries on disk; the
    /// others keep what they had in memory. False for a choice no journaled file system can leave, where a rename
    /// between two directories survives on one side only: a directory then has two names, or lost the one it had.
    pub fn cut(&mut self, kept_on_disk: u8) -> bool {
        let before = self.directory_names();
        for (bit, dir) in self.unflushed().into_iter().enumerate() {
            let node = &mut self.nodes[usize::from(dir)];
            if kept_on_disk & (1 << bit) != 0 {
                node.now = node.durable.clone();
            } else {
                node.durable = node.now.clone();
            }
        }
        let after = self.directory_names();
        (0..self.nodes.len()).all(|i| after[i] <= 1 && (before[i] != 1 || after[i] == 1))
    }

    /// How many names each directory has.
    fn directory_names(&self) -> Vec<usize> {
        let mut names = vec![0; self.nodes.len()];
        for node in &self.nodes {
            for obj in node.now.values() {
                if matches!(self.kind(*obj), Kind::Dir { .. }) {
                    names[usize::from(*obj)] += 1;
                }
            }
        }
        names
    }
}
