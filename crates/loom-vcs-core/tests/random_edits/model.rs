//! The test's own model of what a commit holds and how jj merges it, and of what loom-vcs last saw in a copy.

use std::collections::{BTreeMap, HashSet};

use super::{TEXTS, TYPED};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Entry {
    File { text: String, executable: bool },
    Link(String),
    Dir(BTreeMap<String, Entry>),
}

pub(super) type Tree = BTreeMap<String, Entry>;

impl Entry {
    /// Whether an agent wrote all of it: no text of loom-vcs's for a conflict.
    pub(super) fn is_typed(&self) -> bool {
        match self {
            Entry::File { text, .. } => TEXTS.contains(&text.as_str()),
            Entry::Link(_) => true,
            Entry::Dir(dir) => dir.values().all(Entry::is_typed),
        }
    }
}

/// What a commit has at one name: one entry, a directory with conflicts inside, or a conflict as the number of times
/// each entry is added, less the times it is removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Cell {
    Plain(Option<Entry>),
    Dir(BTreeMap<String, Cell>),
    Conflict(Vec<(Option<Entry>, i32)>),
    /// Not worked out here.
    Unknown,
}

pub(super) type Cells = BTreeMap<String, Cell>;

pub(super) const NOTHING: Cell = Cell::Plain(None);

pub(super) fn cell_at(cells: &Cells, name: &str) -> Cell {
    cells.get(name).cloned().unwrap_or(NOTHING)
}

impl Cell {
    /// The names in it, when it is a directory or nothing.
    pub(super) fn children(&self) -> Option<Cells> {
        match self {
            Cell::Plain(None) => Some(Cells::new()),
            Cell::Plain(Some(Entry::Dir(dir))) => {
                Some(dir.iter().map(|(name, entry)| (name.clone(), Cell::Plain(Some(entry.clone())))).collect())
            }
            Cell::Dir(cells) => Some(cells.clone()),
            _ => None,
        }
    }

    pub(super) fn dir(mut cells: Cells) -> Cell {
        cells.retain(|_, cell| *cell != NOTHING);
        let plain: Option<Tree> = cells
            .iter()
            .map(|(name, cell)| match cell {
                Cell::Plain(Some(entry)) => Some((name.clone(), entry.clone())),
                _ => None,
            })
            .collect();
        match plain {
            Some(dir) => Cell::Plain((!cells.is_empty()).then_some(Entry::Dir(dir))),
            None => Cell::Dir(cells),
        }
    }

    /// The conflict with its sides' modes left out, as its file shows it.
    pub(super) fn text_only(&self) -> Option<BTreeMap<Option<String>, i32>> {
        let Cell::Conflict(terms) = self else { return None };
        let mut sums = BTreeMap::new();
        for (entry, n) in terms {
            let text = match entry {
                Some(Entry::File { text, .. }) => Some(text.clone()),
                None => None,
                Some(_) => return None,
            };
            *sums.entry(text).or_insert(0) += n;
        }
        sums.retain(|_, n| *n != 0);
        Some(sums)
    }

    /// The text a conflict between modes alone shows: its sides' texts merge, and only their modes do not. A deletion
    /// shows as an empty file.
    pub(super) fn shown_text(&self) -> Option<String> {
        let Cell::Conflict(terms) = self else { return None };
        let texts: Option<Vec<(Option<String>, i32)>> = terms
            .iter()
            .map(|(entry, n)| match entry {
                Some(Entry::File { text, .. }) => Some((Some(text.clone()), *n)),
                None => Some((None, *n)),
                Some(_) => None,
            })
            .collect();
        trivial_merge(&texts?).ok().map(Option::unwrap_or_default)
    }

    /// The text its file holds, where that is one text: a file, or a conflict between modes alone.
    pub(super) fn file_text(&self) -> Option<String> {
        match self {
            Cell::Plain(Some(Entry::File { text, .. })) => Some(text.clone()),
            Cell::Conflict(_) => self.shown_text(),
            _ => None,
        }
    }

    /// Whether a side of the conflict is a file that starts with `text`.
    pub(super) fn has_side(&self, text: &str) -> bool {
        let is_one = |(entry, n): &(Option<Entry>, i32)| match entry {
            Some(Entry::File { text: side, .. }) => *n > 0 && side.starts_with(text),
            _ => false,
        };
        matches!(self, Cell::Conflict(terms) if terms.iter().any(is_one))
    }
}

/// The one value that is left when the others cancel out, or that every side agrees on.
pub(super) fn trivial_merge<T: Clone + Ord>(terms: &[(T, i32)]) -> Result<T, Vec<(T, i32)>> {
    let mut sums = BTreeMap::new();
    for (value, n) in terms {
        *sums.entry(value.clone()).or_insert(0) += n;
    }
    let sums: Vec<(T, i32)> = sums.into_iter().filter(|(_, n)| *n != 0).collect();
    match &sums[..] {
        [(value, 1)] => Ok(value.clone()),
        [(value, n), (_, m)] | [(_, m), (value, n)] if n + m == 1 && *n > 0 => Ok(value.clone()),
        _ => Err(sums),
    }
}

/// How entries merge: whole, name by name in directories, or a file's text and mode apart.
pub(super) fn merge(terms: &[(Option<Entry>, i32)]) -> Cell {
    let terms = match trivial_merge(terms) {
        Ok(entry) => return Cell::Plain(entry),
        Err(terms) => terms,
    };
    let dirs: Option<Vec<(Tree, i32)>> = terms
        .iter()
        .map(|(entry, n)| match entry {
            None => Some((Tree::new(), *n)),
            Some(Entry::Dir(dir)) => Some((dir.clone(), *n)),
            _ => None,
        })
        .collect();
    if let Some(dirs) = dirs {
        return Cell::dir(merge_trees(&dirs));
    }
    let files: Option<Vec<((String, bool), i32)>> = terms
        .iter()
        .map(|(entry, n)| match entry {
            Some(Entry::File { text, executable }) => Some(((text.clone(), *executable), *n)),
            _ => None,
        })
        .collect();
    if let Some(files) = files {
        let text = trivial_merge(&files.iter().map(|((text, _), n)| (text.clone(), *n)).collect::<Vec<_>>());
        let mode = trivial_merge(&files.iter().map(|((_, mode), n)| (*mode, *n)).collect::<Vec<_>>());
        if let (Ok(text), Ok(executable)) = (text, mode) {
            return Cell::Plain(Some(Entry::File { text, executable }));
        }
    }
    Cell::Conflict(terms)
}

pub(super) fn merge_trees(trees: &[(Tree, i32)]) -> Cells {
    let names: HashSet<&String> = trees.iter().flat_map(|(tree, _)| tree.keys()).collect();
    let cell = |name: &String| merge(&trees.iter().map(|(tree, n)| (tree.get(name).cloned(), *n)).collect::<Vec<_>>());
    names.into_iter().map(|name| (name.clone(), cell(name))).filter(|(_, cell)| *cell != NOTHING).collect()
}

/// `current` with the difference from `before` to `after`.
pub(super) fn carry(current: &Cell, before: &Cell, after: &Cell) -> Cell {
    if before == after {
        return current.clone();
    }
    if current == before {
        return after.clone();
    }
    let parts = [(current, 1), (before, -1), (after, 1)];
    let whole = |cell: &Cell, sign: i32| match cell {
        Cell::Plain(entry) => Some(vec![(entry.clone(), sign)]),
        Cell::Conflict(terms) => Some(terms.iter().map(|(entry, n)| (entry.clone(), n * sign)).collect()),
        _ => None,
    };
    let terms: Option<Vec<_>> = parts.iter().map(|(cell, sign)| whole(cell, *sign)).collect();
    if let Some(terms) = terms {
        return merge(&terms.concat());
    }
    let dirs: Option<Vec<Cells>> = parts.iter().map(|(cell, _)| cell.children()).collect();
    dirs.map_or(Cell::Unknown, |dirs| Cell::dir(carry_all(&dirs[0], &dirs[1], &dirs[2])))
}

pub(super) fn carry_all(current: &Cells, before: &Cells, after: &Cells) -> Cells {
    let names: HashSet<&String> = [current, before, after].into_iter().flat_map(|cells| cells.keys()).collect();
    let cell = |name: &String| carry(&cell_at(current, name), &cell_at(before, name), &cell_at(after, name));
    names.into_iter().map(|name| (name.clone(), cell(name))).filter(|(_, cell)| *cell != NOTHING).collect()
}

/// `seen` with what an update may have written again without a trace: a value that leaves the same file, a conflict
/// told apart only by a mode, or one that shows the text of a file.
pub(super) fn take_rewrites(seen: &Cells, change: &Cells) -> Cells {
    let mut out = seen.clone();
    for (name, cell) in change {
        let was = cell_at(seen, name);
        if let (Some(inner), Some(was_inner)) = (cell.children(), was.children()) {
            out.insert(name.clone(), Cell::dir(take_rewrites(&was_inner, &inner)));
            continue;
        }
        let same_text = cell.text_only().is_some_and(|text| Some(text) == was.text_only());
        let same_file = cell.file_text().is_some_and(|text| Some(text) == was.file_text());
        if *cell != was && (same_text || same_file) {
            out.insert(name.clone(), cell.clone());
        }
    }
    out
}

/// The paths in conflict under `dir`.
pub(super) fn conflicts_in(dir: &str, cells: &Cells, out: &mut Vec<String>) {
    for (name, cell) in cells {
        match cell {
            Cell::Conflict(_) => out.push(format!("{dir}{name}")),
            Cell::Dir(cells) => conflicts_in(&format!("{dir}{name}/"), cells, out),
            _ => {}
        }
    }
}

/// Whether two accounts agree where both are worked out.
pub(super) fn agree(one: &Cell, other: &Cell) -> bool {
    match (one, other) {
        (Cell::Unknown, _) | (_, Cell::Unknown) => true,
        (Cell::Dir(_), _) | (_, Cell::Dir(_)) => match (one.children(), other.children()) {
            (Some(one), Some(other)) => agree_all(&one, &other),
            _ => false,
        },
        _ => one == other,
    }
}

pub(super) fn agree_all(one: &Cells, other: &Cells) -> bool {
    one.keys().chain(other.keys()).all(|name| agree(&cell_at(one, name), &cell_at(other, name)))
}

/// What loom-vcs last saw or put in a copy: the files, and what they stand for, which for a conflict is not its text.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Seen {
    pub(super) disk: Tree,
    pub(super) of: Cells,
}

pub(super) fn is_half_resolved(new: &Entry, old: Option<&Entry>) -> bool {
    match (new, old) {
        (Entry::File { text: new, .. }, Some(Entry::File { text: old, .. })) => {
            old.contains("%%%%%%%") && TYPED.iter().any(|typed| new.strip_prefix(typed) == Some(old.as_str()))
        }
        _ => false,
    }
}

/// What the files in `new` stand for, when those in `old` stood for `of`. `saved` is what a half resolved conflict was
/// saved as, if that is known.
pub(super) fn stands_for(new: Option<&Entry>, old: Option<&Entry>, of: &Cell, saved: &Cell) -> Cell {
    if new == old {
        return of.clone();
    }
    let tree = |entry: Option<&Entry>| match entry {
        None => Some(Tree::new()),
        Some(Entry::Dir(dir)) => Some(dir.clone()),
        _ => None,
    };
    if let (Some(new), Some(old), Some(of), Some(saved)) = (tree(new), tree(old), of.children(), saved.children()) {
        return Cell::dir(stands_for_all(&new, &old, &of, &saved));
    }
    match new {
        Some(new) if is_half_resolved(new, old) => {
            // Nothing saved yet says nothing. A save that kept no side with the typed line lost the conflict.
            match saved {
                saved if saved.has_side(TYPED[0]) => saved.clone(),
                &NOTHING => Cell::Unknown,
                _ => Cell::Conflict(vec![]),
            }
        }
        _ => Cell::Plain(new.cloned()),
    }
}

pub(super) fn stands_for_all(new: &Tree, old: &Tree, of: &Cells, saved: &Cells) -> Cells {
    let names: HashSet<&String> = new.keys().chain(old.keys()).chain(of.keys()).collect();
    let cell = |name: &String| stands_for(new.get(name), old.get(name), &cell_at(of, name), &cell_at(saved, name));
    names.into_iter().map(|name| (name.clone(), cell(name))).filter(|(_, cell)| *cell != NOTHING).collect()
}

impl Seen {
    /// The account after an update moved files: where the disk changed, it holds what the change has there.
    pub(super) fn after_moves(&self, before: &Tree, after: &Tree, change: &Cells) -> Seen {
        let mut seen = self.clone();
        for name in ["a", "b", "i.log"] {
            let (was, is) = (before.get(name), after.get(name));
            if was == is {
                continue;
            }
            if let Some(Entry::File { .. } | Entry::Link(_)) = is {
                seen.disk.insert(name.into(), is.unwrap().clone());
                seen.of.insert(name.into(), cell_at(change, name));
                continue;
            }
            let dir = |entry: Option<&Entry>| match entry {
                Some(Entry::Dir(dir)) => dir.clone(),
                _ => Tree::new(),
            };
            let (was, is) = (dir(was), dir(is));
            let (mut disk, mut of) = (dir(self.disk.get(name)), cell_at(&self.of, name).children().unwrap_or_default());
            let target = cell_at(change, name).children().unwrap_or_default();
            for child in ["x", "y"] {
                if was.get(child) != is.get(child) {
                    of.insert(child.into(), cell_at(&target, child));
                    disk.remove(child);
                    disk.extend(is.get(child).map(|entry| (child.to_string(), entry.clone())));
                }
            }
            seen.disk.remove(name);
            if !disk.is_empty() {
                seen.disk.insert(name.into(), Entry::Dir(disk));
            }
            seen.of.insert(name.into(), Cell::dir(of));
        }
        seen.of.retain(|_, cell| *cell != NOTHING);
        seen
    }
}
