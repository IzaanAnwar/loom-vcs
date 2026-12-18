//! Agents that edit, save and update at random, beside rebases, undos and processes that die, against one rule: the
//! last saved tree of a copy is exactly what loom-vcs last saw or put at each path, and what differs from it is an
//! edit, which the change then holds.
//!
//! The test keeps its own account of both: the files on disk, which it reads itself, and what loom-vcs last saw or put
//! at each path (`Seen`). From those and the commits before an operation it works out what the operation has to leave.
//!
//! A failure prints its seed. `LOOM_VCS_RANDOM_SEEDS=<first>+<count>` runs other seeds than the fixed ones.

#![cfg(all(feature = "test-fault", unix))]

mod common;
#[path = "random_edits/files.rs"]
mod files;
#[path = "random_edits/model.rs"]
mod model;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::Ordering;

use common::{Env, prov};
use files::{put, read_entry, remove};
use loom_vcs_core::engine::{BackendKind, Rev};
use loom_vcs_core::fault::{KILLED_AT, PAUSED_AT};
use model::*;

/// The seeds every run covers, and the steps of each.
const SEEDS: (u64, u64) = (1, 60);
/// Seeds beyond those that found a fault the others miss. Each holds only while this test draws its numbers as it does
/// now.
const FOUND: &[u64] = &[80];
const STEPS: usize = 40;

/// `a` is a file or a directory; `i.log` is ignored.
const PATHS: &[&str] = &["a", "a/x", "a/y", "b", "i.log"];
const TEXTS: &[&str] = &["1\n", "2\n", "<<<<<<< mine\n3\n=======\n"];
/// What is typed above the marks of a conflict. The second one makes loom-vcs want longer marks than it has written.
const TYPED: &[&str] = &["typed above\n", "typed above\n------\n"];

const POINTS: &[&str] = &[
    "write_atomic.rename.before",
    "wc.lock.before",
    "wc.snapshot.after",
    "tx.write.before",
    "tx.publish.before",
    "op_heads.add.before",
    "op_heads.remove_old.before",
    "op_heads.remove_old.after",
    "tx.publish.after",
    "wc.finish.before",
    "wc.check_out.before",
    "wc.check_out.after",
    "wc.place.before",
    "wc.placed",
    "wc.updated",
];
const PAUSES: &[&str] = &["wc.check_out.before", "wc.check_out.after", "wc.place.before", "wc.placed"];

/// splitmix64: the same numbers everywhere.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

struct WorkingCopy {
    name: String,
    path: PathBuf,
    /// More than one after a kill that leaves no trace of how far it came.
    seen: Vec<Seen>,
    /// What was at each path before, to be put back.
    earlier: Vec<(String, Option<Entry>)>,
    /// A save that died before it published, and nothing of this copy ran since: its state names that save until then.
    unpublished: bool,
}

impl WorkingCopy {
    fn disk(&self) -> Tree {
        match read_entry(&self.path) {
            Some(Entry::Dir(dir)) => dir,
            _ => Tree::new(),
        }
    }

    /// Whether files that are ignored, or in a repository of their own, are on disk without being in `seen`.
    fn has_unsaved_files(&self) -> bool {
        self.path.join("a/.git").exists() || self.seen.iter().any(|seen| self.saves(self.disk(), seen) != self.disk())
    }

    /// The files of `disk` that a save takes: not the ignored ones, nor those of a repository inside, unless it has them already.
    fn saves(&self, mut disk: Tree, seen: &Seen) -> Tree {
        if !seen.disk.contains_key("i.log") {
            disk.remove("i.log");
        }
        if self.path.join("a/.git").exists()
            && let Some(Entry::Dir(dir)) = disk.get_mut("a")
        {
            let known = match seen.disk.get("a") {
                Some(Entry::Dir(known)) => known.clone(),
                _ => Tree::new(),
            };
            dir.retain(|name, _| known.contains_key(name));
            if dir.is_empty() {
                disk.remove("a");
            }
        }
        disk
    }
}

#[derive(Debug)]
enum Outcome {
    Done { behind: Option<bool>, conflicts: Option<Vec<String>> },
    Refused(String),
    Killed,
}

/// A running engine action in another process.
struct Process(Child, BufReader<ChildStderr>);

impl Process {
    fn end(mut self) -> Outcome {
        let mut said = String::new();
        self.1.read_to_string(&mut said).unwrap();
        let status = self.0.wait().unwrap();
        match (status.success(), said.contains(KILLED_AT)) {
            (true, _) => Outcome::Done { behind: None, conflicts: None },
            (_, true) => Outcome::Killed,
            _ if status.code() == Some(1) => Outcome::Refused(said),
            _ => panic!("the process died: {said}"),
        }
    }
}

struct World {
    env: Env,
    random: Random,
    copies: Vec<WorkingCopy>,
    trunk: String,
    /// Commits of trunk, which nobody moves.
    fixed: HashSet<String>,
    commits: HashMap<String, Cells>,
    /// Trees and file texts read with git so far: each is read once.
    trees: HashMap<String, Tree>,
    texts: HashMap<String, String>,
    steps: Vec<String>,
    /// A bare repository to push to, made on the first push.
    remote: Option<PathBuf>,
}

impl World {
    fn new(seed: u64) -> Self {
        let env = Env::with_seed(BackendKind::Git, seed);
        let root = env.store.root_commit_id();
        let files: &[(&str, Option<&[u8]>)] =
            &[(".gitignore", Some(b"*.log\n")), ("a/x", Some(b"1\n")), ("b", Some(b"1\n"))];
        let trunk = env.store.write_change(&Rev::Commit(&root), files, "trunk", &prov("trunk")).unwrap().commit_id;
        let mut world = Self {
            env,
            random: Random(seed),
            copies: vec![],
            fixed: [root, trunk.clone()].into(),
            trunk,
            commits: HashMap::new(),
            trees: HashMap::new(),
            texts: HashMap::new(),
            steps: vec![],
            remote: None,
        };
        for n in 0..1 + world.random.below(3) {
            world.add_copy(n);
        }
        world
    }

    fn add_copy(&mut self, n: usize) {
        let name = format!("w{n}");
        let path = self.env.wc_path(&name);
        let on = if n > 0 { Some(format!("w{}", self.random.below(n))) } else { None };
        let store = self.env.reopen();
        match (&on, self.random.below(3)) {
            (Some(on), 0) => store.edit_working_copy(&name, &path, &Rev::WorkingCopy(on), &prov("setup")),
            (Some(on), 1) => store.add_working_copy(&name, &path, Some(&Rev::WorkingCopy(on)), &prov("setup")),
            _ => store.add_working_copy(&name, &path, Some(&Rev::Commit(&self.trunk)), &prov("setup")),
        }
        .unwrap();
        self.steps.push(format!("{name} is made beside {on:?}"));
        let of = self.change(&name);
        let copy = WorkingCopy { name, path, seen: vec![], earlier: vec![], unpublished: false };
        self.copies.push(WorkingCopy { seen: vec![Seen { disk: copy.disk(), of }], ..copy });
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git").arg("--git-dir").arg(self.env.store.git_dir()).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    fn git_tree(&mut self, id: &str) -> Tree {
        if let Some(tree) = self.trees.get(id) {
            return tree.clone();
        }
        let listed = String::from_utf8(self.git(&["ls-tree", "-r", "-z", id])).unwrap();
        let entries: Vec<(&str, &str, &str)> = listed
            .split_terminator('\0')
            .map(|line| {
                let (meta, path) = line.split_once('\t').unwrap();
                let [mode, _, blob] = meta.split(' ').collect::<Vec<_>>()[..] else { panic!("{line}") };
                (mode, blob, path)
            })
            .filter(|(_, _, path)| *path != ".gitignore")
            .collect();
        self.read_texts(entries.iter().map(|(_, blob, _)| *blob));
        let mut tree = Tree::new();
        for (mode, blob, path) in entries {
            let text = self.texts[blob].clone();
            let entry = match mode {
                "120000" => Entry::Link(text),
                mode => Entry::File { text, executable: mode == "100755" },
            };
            match path.split_once('/') {
                None => {
                    tree.insert(path.into(), entry);
                }
                Some((dir, name)) => match tree.entry(dir.into()).or_insert(Entry::Dir(Tree::new())) {
                    Entry::Dir(dir) => {
                        dir.insert(name.into(), entry);
                    }
                    _ => panic!("{path} is in a file"),
                },
            }
        }
        self.trees.insert(id.into(), tree.clone());
        tree
    }

    /// Reads the texts of the blobs not read yet, with one git process.
    fn read_texts<'a>(&mut self, blobs: impl Iterator<Item = &'a str>) {
        let missing: Vec<&str> = blobs.filter(|blob| !self.texts.contains_key(*blob)).collect();
        if missing.is_empty() {
            return;
        }
        let mut git = Command::new("git")
            .arg("--git-dir")
            .arg(self.env.store.git_dir())
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        git.stdin.take().unwrap().write_all(format!("{}\n", missing.join("\n")).as_bytes()).unwrap();
        let out = git.wait_with_output().unwrap();
        assert!(out.status.success());
        let mut rest = &out.stdout[..];
        for blob in missing {
            let header_end = rest.iter().position(|byte| *byte == b'\n').unwrap();
            let header = std::str::from_utf8(&rest[..header_end]).unwrap();
            let size: usize = header.rsplit(' ').next().unwrap().parse().expect(header);
            let text = String::from_utf8(rest[header_end + 1..header_end + 1 + size].to_vec()).unwrap();
            self.texts.insert(blob.to_string(), text);
            rest = &rest[header_end + 2 + size..];
        }
    }

    /// What a commit holds, read with git. A conflicted commit names its trees in turn: one added, one removed.
    fn commit(&mut self, id: &str) -> Cells {
        if let Some(cells) = self.commits.get(id) {
            return cells.clone();
        }
        let raw = String::from_utf8(self.git(&["cat-file", "commit", id])).unwrap();
        let trees = raw.lines().find_map(|line| line.strip_prefix("jj:trees ")).map(str::to_string);
        let trees = trees.unwrap_or_else(|| raw.lines().next().unwrap().strip_prefix("tree ").unwrap().to_string());
        let trees = trees.split(' ').enumerate();
        let terms: Vec<_> = trees.map(|(n, tree)| (self.git_tree(tree), if n % 2 == 0 { 1 } else { -1 })).collect();
        let cells = merge_trees(&terms);
        self.commits.insert(id.into(), cells.clone());
        cells
    }

    fn commit_of(&self, name: &str) -> (String, Vec<String>) {
        let change = self.env.reopen().show(&Rev::WorkingCopy(name)).unwrap();
        (change.commit_id, change.parent_commit_ids)
    }

    fn change(&mut self, name: &str) -> Cells {
        let (id, _) = self.commit_of(name);
        self.commit(&id)
    }

    fn newest_operation(&self) -> String {
        self.env.reopen().oplog(1).unwrap().remove(0).id
    }

    fn commits_of_all(&self) -> Vec<(String, Vec<String>)> {
        self.copies.iter().map(|copy| self.commit_of(&copy.name)).collect()
    }

    /// The changes of the copies nobody saved moved only as their parents did.
    fn check_the_others(&mut self, before: &[(String, Vec<String>)], saved: Option<usize>) {
        let after = self.commits_of_all();
        for n in 0..self.copies.len() {
            let same = saved.is_some_and(|saved| before[saved].0 == before[n].0);
            if same {
                if after[n].0 != after[saved.unwrap()].0 {
                    panic!("{} is on another version of the change", self.copies[n].name);
                }
                continue;
            }
            let ([was_on], [is_on]) = (&before[n].1[..], &after[n].1[..]) else { continue };
            let [was, is, old, new] = [&before[n].0, &after[n].0, was_on, is_on].map(|id| self.commit(id));
            let expected = carry_all(&was, &old, &new);
            if !agree_all(&expected, &is) {
                let name = &self.copies[n].name;
                panic!("the change of {name} is\n  {is:?}\nnot\n  {expected:?}\nit was\n  {was:?}");
            }
        }
    }

    fn start(&self, n: usize, action: &str, faults: &[(&str, &str)]) -> Process {
        let copy = &self.copies[n];
        let mut child = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
            .args(["git", self.env.store.root().to_str().unwrap(), &copy.name, copy.path.to_str().unwrap(), action])
            .envs(faults.iter().copied())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        Process(child, stderr)
    }

    /// Saves or updates a copy, in this process or in one that dies at some point, and checks what it left.
    fn save(&mut self, n: usize, update: bool, kill_at: Option<String>) {
        let action = if update { "update" } else { "snapshot" };
        self.steps.push(format!("w{n}: {action}, killed at {kill_at:?}"));
        let operation = self.newest_operation();
        let commits = self.commits_of_all();
        let disk = self.copies[n].disk();
        let end = match &kill_at {
            Some(point) => self.start(n, action, &[("LOOM_VCS_KILL_AT", point)]).end(),
            None => {
                let (store, copy) = (self.env.reopen(), &self.copies[n]);
                let done = if update {
                    store.update(&copy.name, &copy.path, &prov(&copy.name))
                } else {
                    store.snapshot(&copy.name, &copy.path, &prov(&copy.name))
                };
                match done {
                    Ok(outcome) => Outcome::Done {
                        behind: Some(outcome.behind.is_some()),
                        conflicts: Some(outcome.change.conflicted_paths),
                    },
                    Err(e) => Outcome::Refused(e.to_string()),
                }
            }
        };
        self.steps.push(format!("  {end:?}"));
        let published = self.newest_operation() != operation;
        let moved = self.copies[n].disk();
        if !update && moved != disk {
            panic!("a save changed files: {disk:?}\nare now {moved:?}");
        }
        let killed = matches!(end, Outcome::Killed);
        self.copies[n].unpublished = killed && !published;
        self.check_the_others(&commits, Some(n));
        self.check_saved(n, &commits[n].0, &disk, killed && !published && moved == disk);
        self.note_moves(n, &disk, &moved);
        if self.check_end(n, update, end, &HashSet::new()) {
            // Only the order of a conflict's sides differs, so an update rewrites conflicted files and nothing else.
            let (before, change) = (self.copies[n].disk(), self.change(&format!("w{n}")));
            self.save(n, true, None);
            let after = self.copies[n].disk();
            let mut moved = vec![];
            conflicts_in("", &change, &mut moved);
            for name in before.keys().chain(after.keys()) {
                let rewritten = moved.iter().any(|path| path == name || path.starts_with(&format!("{name}/")));
                assert!(
                    before.get(name) == after.get(name) || rewritten,
                    "w{n}: {name} moved though nothing was behind"
                );
            }
            assert_eq!(self.change(&format!("w{n}")), change, "w{n}: the change moved though nothing was behind");
        }
    }

    /// The change holds what differs in `files` from what was seen, and nothing else is new in it. `unsure`: the process died and
    /// left no operation, so nothing may have been saved.
    fn check_saved(&mut self, n: usize, before: &str, files: &Tree, unsure: bool) {
        self.copies[n].seen = self.saved(n, before, files, unsure).unwrap_or_else(|wrong| panic!("{wrong}"));
    }

    /// What was seen, if `files` were saved as `check_saved` wants it.
    fn saved(&mut self, n: usize, before: &str, files: &Tree, unsure: bool) -> Result<Vec<Seen>, String> {
        let before = self.commit(before);
        let after = self.change(&format!("w{n}"));
        let copy = &self.copies[n];
        let (mut seen, mut wrong) = (vec![], String::new());
        for old in &copy.seen {
            let disk = copy.saves(files.clone(), old);
            // Alone with its change, a save says itself what it made of a half resolved conflict.
            let mut of = stands_for_all(&disk, &old.disk, &old.of, &Cells::new());
            for (name, cell) in stands_for_all(&disk, &old.disk, &old.of, &after) {
                if cell_at(&before, &name) == cell_at(&old.of, &name) {
                    of.insert(name, cell);
                }
            }
            let expected = carry_all(&before, &old.of, &of);
            if unsure && after == before {
                seen.push(old.clone());
            }
            if agree_all(&expected, &after) {
                seen.push(Seen { disk, of });
            } else {
                wrong += &format!("\nexpected\n  {expected:?}\nfrom files\n  {disk:?}\nand seen\n  {old:?}");
            }
        }
        if seen.is_empty() {
            return Err(format!("the change of w{n} is\n  {after:?}\nit was\n  {before:?}{wrong}"));
        }
        seen.dedup();
        Ok(seen)
    }

    fn note_moves(&mut self, n: usize, before: &Tree, after: &Tree) {
        let change = self.change(&format!("w{n}"));
        let mut all = vec![];
        for seen in &self.copies[n].seen {
            let moved = seen.after_moves(before, after, &change);
            // A conflict written again with the same text, its sides told apart only by a mode, leaves no trace.
            let mut rewritten = moved.clone();
            rewritten.of = take_rewrites(&moved.of, &change);
            all.extend([moved, rewritten]);
        }
        all.dedup();
        self.copies[n].seen = all;
    }

    /// `edited` are the paths an agent touched while the update ran.
    /// Returns whether the copy was said to be behind a change it already has: one whose conflicts store their sides in
    /// another order than its files show them.
    fn check_end(&mut self, n: usize, update: bool, end: Outcome, edited: &HashSet<String>) -> bool {
        let change = self.change(&format!("w{n}"));
        let copy = &self.copies[n];
        match end {
            Outcome::Killed => {}
            Outcome::Refused(why) => {
                if !update || (edited.is_empty() && !copy.has_unsaved_files()) {
                    panic!("refused: {why}");
                }
            }
            Outcome::Done { behind, conflicts } => {
                let mut left = vec![];
                conflicts_in("", &change, &mut left);
                if conflicts.as_ref().is_some_and(|named| *named != left) {
                    panic!("w{n} has conflicts in {left:?}, and is said to have them in {conflicts:?}");
                }
                let of: Vec<Cells> = copy.seen.iter().map(|seen| seen.of.clone()).collect();
                let current = of.iter().any(|of| agree_all(of, &change));
                if update || behind == Some(false) {
                    // The marks of a conflict stand for it. Everything else has to be there as it is.
                    if !current {
                        panic!("w{n} is up to date, but its files are {of:?}\nand its change {change:?}");
                    }
                    let marks = |entry: Option<&Entry>, cell: &Cell| match entry {
                        Some(Entry::File { text, .. }) => match cell.shown_text() {
                            Some(shown) => *text == shown,
                            None => text.contains("<<<<<<<") || text.starts_with("Conflict:"),
                        },
                        _ => false,
                    };
                    for seen in &copy.seen {
                        for (name, cell) in &seen.of {
                            if matches!(cell, Cell::Conflict(_)) && !marks(seen.disk.get(name), cell) {
                                panic!("{name} is a conflict without marks: {:?}, {cell:?}", seen.disk.get(name));
                            }
                        }
                    }
                } else if behind == Some(true) && of.iter().all(|of| *of == change) {
                    return true;
                }
                if update {
                    for seen in &mut self.copies[n].seen {
                        seen.of = change.clone();
                    }
                }
            }
        }
        false
    }

    /// An update during which the agent goes on working.
    fn update_while_editing(&mut self, n: usize) {
        let point = *self.random.pick(PAUSES);
        self.steps.push(format!("w{n}: update, held at {point}"));
        let commits = self.commits_of_all();
        let disk = self.copies[n].disk();
        let mut other = self.start(n, "update", &[("LOOM_VCS_PAUSE_AT", point)]);
        let mut line = String::new();
        other.1.read_line(&mut line).unwrap();
        let held = line.starts_with(PAUSED_AT);
        let mut edited = HashSet::new();
        // What it says before it ends is a refusal.
        let end = if held {
            let (saved, version) = (self.saved(n, &commits[n].0, &disk, false), self.commit_of(&format!("w{n}")).0);
            let moved = self.copies[n].disk();
            for _ in 0..1 + self.random.below(2) {
                edited.extend(self.edit(n));
            }
            let before = self.copies[n].disk();
            let _ = other.0.stdin.take().unwrap().write_all(b"\n");
            let end = other.end();
            self.check_the_others(&commits, Some(n));
            match saved {
                Ok(seen) if self.commit_of(&format!("w{n}")).0 == version => {
                    self.copies[n].seen = seen;
                    self.note_moves(n, &disk, &moved);
                }
                // It was held while it took in an earlier update that had died, and saved after that, edits included.
                _ => {
                    assert_eq!((&version, &moved), (&commits[n].0, &disk), "it was held after it saved something else");
                    self.check_saved(n, &version, &before, false);
                    edited.clear();
                }
            }
            let after = self.copies[n].disk();
            self.note_moves(n, &before, &after);
            end
        } else {
            let end = other.end();
            self.check_the_others(&commits, Some(n));
            self.check_saved(n, &commits[n].0, &disk, false);
            let moved = self.copies[n].disk();
            self.note_moves(n, &disk, &moved);
            match end {
                Outcome::Refused(rest) => Outcome::Refused(line + &rest),
                end => end,
            }
        };
        self.steps.push(format!("  {end:?}"));
        self.copies[n].unpublished = false;
        let only_order = self.check_end(n, true, end, &edited);
        assert!(!only_order, "an update says nothing about being behind");
    }

    /// One thing an agent does to the files. Returns the top name of what it touched.
    fn edit(&mut self, n: usize) -> Option<String> {
        let path = *self.random.pick(PATHS);
        let root = self.copies[n].path.clone();
        let now = match path.split_once('/') {
            Some((dir, _)) if !root.join(dir).symlink_metadata().is_ok_and(|meta| meta.is_dir()) => None,
            _ => read_entry(&root.join(path)),
        };
        let change = self.change(&format!("w{n}"));
        // A line typed above a conflict's marks, often where there is one. Only where nothing else moved, so it is
        // known what is being resolved.
        let in_sync = self.copies[n].seen.iter().all(|seen| agree_all(&seen.of, &change));
        let marked: Vec<(&str, String, bool)> = PATHS
            .iter()
            .filter_map(|path| match read_entry(&root.join(path)) {
                Some(Entry::File { text, executable }) if text.contains("%%%%%%%") && !text.starts_with(TYPED[0]) => {
                    Some((*path, text, executable))
                }
                _ => None,
            })
            .collect();
        if in_sync && !marked.is_empty() && self.random.one_in(2) {
            let (path, text, executable) = self.random.pick(&marked).clone();
            let typed = self.random.pick(TYPED);
            let new = Entry::File { text: format!("{typed}{text}"), executable };
            self.steps.push(format!("w{n}: {path} = {new:?}"));
            put(&root, path, Some(&new));
            return Some(path[..1].into());
        }
        let new = match self.random.below(10) {
            0 | 1 => None,
            2 if path == "a" && root.join("a").symlink_metadata().is_ok_and(|meta| meta.is_dir()) => {
                self.steps.push(format!("w{n}: a becomes a repository"));
                std::fs::create_dir_all(root.join("a/.git")).unwrap();
                std::fs::write(root.join("a/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
                return None;
            }
            3 if path != "i.log" => Some(Entry::Link(self.random.pick(&["b", "."]).to_string())),
            4 | 5 => match &now {
                Some(now @ Entry::File { text, executable }) if now.is_typed() => {
                    Some(Entry::File { text: text.clone(), executable: !executable })
                }
                _ => None,
            },
            6 | 7 if !self.copies[n].earlier.is_empty() => {
                let (path, entry) = self.random.pick(&self.copies[n].earlier).clone();
                self.steps.push(format!("w{n}: puts back {path}: {entry:?}"));
                put(&root, &path, entry.as_ref());
                return Some(path[..1].into());
            }
            _ => Some(Entry::File { text: self.random.pick(TEXTS).to_string(), executable: false }),
        };
        self.steps.push(format!("w{n}: {path} = {new:?}"));
        if now.as_ref().is_none_or(Entry::is_typed) {
            self.copies[n].earlier.push((path.into(), now));
        }
        put(&root, path, new.as_ref());
        Some(path[..1].into())
    }

    fn move_trunk(&mut self) {
        let has = self.commit(&self.trunk.clone());
        let path = *self.random.pick(PATHS);
        let text = self.random.pick(TEXTS).as_bytes();
        let delete = self.random.one_in(4);
        let mut files: Vec<(&str, Option<&[u8]>)> = vec![];
        let a = cell_at(&has, "a").children();
        match path {
            // A file where the directory was, or the other way round.
            "a" => files.extend(
                ["a/x", "a/y"]
                    .into_iter()
                    .filter(|p| a.as_ref().is_some_and(|a| a.contains_key(&p[2..])))
                    .map(|p| (p, None)),
            ),
            "a/x" | "a/y" if a.is_none() => files.push(("a", None)),
            _ => {}
        }
        let there = match path.split_once('/') {
            Some((_, name)) => a.is_some_and(|a| a.contains_key(name)),
            None => has.contains_key(path),
        };
        if !delete {
            files.push((path, Some(text)));
        } else if there && !files.iter().any(|(p, _)| *p == path) && !(path == "a" && !files.is_empty()) {
            files.push((path, None));
        }
        self.steps.push(format!("trunk: {files:?}"));
        let on = Rev::Commit(&self.trunk);
        let next = self.env.reopen().write_change(&on, &files, "trunk", &prov("trunk")).unwrap().commit_id;
        self.fixed.insert(next.clone());
        self.trunk = next;
    }

    /// Moves a copy's change, or the one below it, onto trunk or another copy's change.
    fn rebase(&mut self) {
        let n = self.random.below(self.copies.len());
        let commits = self.commits_of_all();
        let (mut source, parents) = commits[n].clone();
        if self.random.one_in(2) && !self.fixed.contains(&parents[0]) {
            source = parents[0].clone();
        }
        let onto = if self.random.one_in(4) { self.random.pick(&commits).0.clone() } else { self.trunk.clone() };
        let done = self.env.reopen().rebase(&Rev::Commit(&source), &Rev::Commit(&onto), &prov("trunk"));
        self.steps.push(format!("rebase {source} (w{n}) onto {onto}: {:?}", done.is_ok()));
        self.check_the_others(&commits, None);
    }

    /// Pushes a copy's change, or the one below it. Only a change that is on some disk as it is may go out.
    fn push(&mut self) {
        let remote = self.remote.get_or_insert_with(|| {
            let remote = self.env.dir.path().join("remote.git");
            loom_vcs_fixtures::git::Repo::init_bare(&remote);
            self.env.store.authorize_local_remote(&remote).unwrap();
            remote
        });
        let remote = remote.display().to_string();
        let n = self.random.below(self.copies.len());
        let commits = self.commits_of_all();
        let (mut pushed, parents) = commits[n].clone();
        if self.random.one_in(2) && !self.fixed.contains(&parents[0]) {
            pushed = parents[0].clone();
        }
        let done = self.env.reopen().push("origin", &remote, &format!("b{n}"), &Rev::Commit(&pushed), &[], &prov("a"));
        self.steps.push(format!("push {pushed} (w{n}): {done:?}"));
        let mut has = vec![];
        conflicts_in("", &self.commit(&pushed), &mut has);
        let editors: Vec<usize> =
            (0..self.copies.len()).filter(|n| commits[*n].0 == pushed || commits[*n].1.contains(&pushed)).collect();
        let mut tried = vec![];
        for n in &editors {
            let change = self.commit(&commits[*n].0.clone());
            tried.push(self.copies[*n].seen.iter().map(|seen| agree_all(&seen.of, &change)).collect::<Vec<_>>());
        }
        match done.map_err(|e| e.to_string()) {
            Ok(_) if !has.is_empty() => panic!("a conflicted change was pushed"),
            Ok(_) => assert!(editors.is_empty() || tried.iter().any(|seen| seen.contains(&true)), "pushed untried"),
            // A commit below the pushed one, which would reach the remote too, may be the conflicted one.
            Err(e) if e.contains("is conflicted") => {
                let id = e.split_once("commit ").and_then(|(_, rest)| rest.split(' ').next()).expect("a commit");
                let mut its = vec![];
                conflicts_in("", &self.commit(id), &mut its);
                assert!(!its.is_empty(), "{e}");
            }
            // A copy whose save died before it published is asked about with that save's state until it runs again.
            Err(e) => {
                assert!(e.contains("nobody has tried it"), "{e}");
                let sure =
                    editors.iter().zip(&tried).any(|(n, seen)| !self.copies[*n].unpublished && !seen.contains(&false));
                assert!(!editors.is_empty() && !sure, "refused: {e}");
            }
        }
    }

    fn undo(&mut self) {
        let store = self.env.reopen();
        let recent = store.oplog(3).unwrap();
        let operation = self.random.pick(&recent).clone();
        let undoable = ["snapshot", "rebase", "new change"].iter().any(|what| operation.description.starts_with(what));
        if undoable {
            let done = store.undo(&operation.id, &prov("undo"));
            self.steps.push(format!("undo {:?}: {:?}", operation.description, done.is_ok()));
        }
    }

    fn step(&mut self) {
        let n = self.random.below(self.copies.len());
        match self.random.below(100) {
            0..50 => {
                self.edit(n);
            }
            50..82 => {
                let update = self.random.one_in(2);
                let mut kill_at = None;
                if self.random.one_in(3) {
                    kill_at = Some(format!("{}#{}", self.random.pick(POINTS), 1 + self.random.below(3)));
                }
                self.save(n, update, kill_at.clone());
                if kill_at.is_some() && self.random.one_in(3) {
                    let point = format!("{}#{}", self.random.pick(POINTS), 1 + self.random.below(2));
                    self.save(n, true, Some(point));
                }
            }
            82..86 => self.update_while_editing(n),
            86..95 => {
                for _ in 0..1 + self.random.below(3) {
                    self.move_trunk();
                }
                self.rebase();
            }
            95..97 => {
                let commits = self.commits_of_all();
                self.steps.push(format!("w{n}: a new change"));
                self.env.reopen().new_change(&format!("w{n}"), &prov("a")).unwrap();
                let (before, after) = (self.commit(&commits[n].0), self.change(&format!("w{n}")));
                assert_eq!(before, after);
            }
            97 => self.push(),
            _ => self.undo(),
        }
    }
}

fn run(seed: u64) -> Result<(), String> {
    let mut world = World::new(seed);
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for _ in 0..STEPS {
            world.step();
        }
        // Whatever happened, everybody can save and update in the end.
        for n in 0..world.copies.len() {
            remove(&world.copies[n].path.join("a/.git"));
            world.save(n, false, None);
            remove(&world.copies[n].path.join("i.log"));
            world.save(n, true, None);
        }
    }));
    done.map_err(|e| {
        let what = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()));
        let (what, steps) = (what.unwrap_or_default(), world.steps.join("\n  "));
        format!("seed {seed} (LOOM_VCS_RANDOM_SEEDS={seed}+1 runs it alone): {what}\nafter:\n  {steps}")
    })
}

#[test]
fn what_agents_do_is_saved_and_never_undone() {
    let asked = std::env::var("LOOM_VCS_RANDOM_SEEDS").ok().map(|seeds| {
        let (first, count) = seeds.split_once('+').expect("<first>+<count>");
        let (first, count): (u64, u64) = (first.parse().unwrap(), count.parse().unwrap());
        (first..first + count).collect::<Vec<_>>()
    });
    let seeds = asked.unwrap_or_else(|| (SEEDS.0..SEEDS.0 + SEEDS.1).chain(FOUND.iter().copied()).collect());
    let count = seeds.len();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failures = std::sync::Mutex::new(vec![]);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(&seed) = seeds.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    if let Err(failure) = run(seed) {
                        failures.lock().unwrap().push(failure);
                    }
                }
            });
        }
    });
    let (partial, checks) = (PARTIAL_CHECKS.load(Ordering::Relaxed), CHECKS.load(Ordering::Relaxed));
    eprintln!("{partial} of {checks} checks met a value not worked out exactly");
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{} of {count} seeds failed\n{}", failures.len(), failures.join("\n\n"));
}
