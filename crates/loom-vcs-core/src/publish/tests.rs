//! The publish rules over a store, a remote and a host kept in memory: which changes are sent and why, every refusal,
//! and fresh branches.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use super::naming::first_name;
use super::*;
use crate::host::{NewPull, PrState, PullEdit, PullRequest};
use crate::records::{BranchRecord, BranchState, MemoryRecords, PublishRecord, read, write};
use crate::rule::{Failure, Next, Rule};

type Files = BTreeMap<String, Vec<u8>>;

struct Commit {
    parent: Option<CommitId>,
    description: String,
    files: Files,
}

fn apply(tree: &mut Files, files: &[(&str, Option<&str>)]) {
    for (path, text) in files {
        match text {
            Some(text) => tree.insert(path.to_string(), text.as_bytes().to_vec()),
            None => tree.remove(*path),
        };
    }
}

/// Commits as whole trees. A patch is the files a commit changes against its parent; it moves onto another parent
/// when every file it changes is as it was on its own parent.
#[derive(Default)]
struct History {
    commits: HashMap<CommitId, Commit>,
    next: u8,
}

impl History {
    fn root(&mut self, files: &[(&str, &str)]) -> CommitId {
        let files = files.iter().map(|(path, text)| (path.to_string(), text.as_bytes().to_vec())).collect();
        self.add(None, "", files)
    }

    /// A commit on `parent` changing `files` (`None` deletes).
    fn commit(&mut self, parent: &CommitId, description: &str, files: &[(&str, Option<&str>)]) -> CommitId {
        let mut tree = self.commits[parent].files.clone();
        apply(&mut tree, files);
        self.add(Some(parent.clone()), description, tree)
    }

    /// `commit`'s own patch and description put on `parent`.
    fn rebase(&mut self, commit: &CommitId, parent: &CommitId) -> CommitId {
        let own: Vec<(String, Option<String>)> = self
            .diff(commit)
            .into_iter()
            .map(|file| (file.path, file.after.map(|b| String::from_utf8(b).unwrap())))
            .collect();
        let own: Vec<(&str, Option<&str>)> = own.iter().map(|(p, t)| (p.as_str(), t.as_deref())).collect();
        let description = self.commits[commit].description.clone();
        self.commit(parent, &description, &own)
    }

    /// `commit` with `files` changed, on the same parent and with the same description.
    fn amend(&mut self, commit: &CommitId, files: &[(&str, Option<&str>)]) -> CommitId {
        let Commit { parent, description, files: tree } = &self.commits[commit];
        let (parent, description, mut tree) = (parent.clone(), description.clone(), tree.clone());
        apply(&mut tree, files);
        self.add(parent, &description, tree)
    }

    fn describe(&mut self, commit: &CommitId, description: &str) -> CommitId {
        let parent = self.commits[commit].parent.clone().unwrap();
        let files = self.commits[commit].files.clone();
        self.add(Some(parent), description, files)
    }

    fn add(&mut self, parent: Option<CommitId>, description: &str, files: Files) -> CommitId {
        self.next += 1;
        let id = CommitId::new(&[0xc0, self.next]).unwrap();
        self.commits.insert(id.clone(), Commit { parent, description: description.into(), files });
        id
    }

    fn diff(&self, commit: &CommitId) -> Vec<FileChange> {
        let after = &self.commits[commit].files;
        let before = &self.commits[self.commits[commit].parent.as_ref().unwrap()].files;
        let paths: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        paths
            .into_iter()
            .filter(|path| before.get(*path) != after.get(*path))
            .map(|path| FileChange {
                path: path.clone(),
                before: before.get(path).cloned(),
                after: after.get(path).cloned(),
            })
            .collect()
    }
}

impl Contents for History {
    fn own_diff(&self, commit: &CommitId) -> Result<Vec<FileChange>, Failure> {
        Ok(self.diff(commit))
    }

    fn parent(&self, commit: &CommitId) -> Result<CommitId, Failure> {
        Ok(self.commits[commit].parent.clone().unwrap())
    }

    fn description(&self, commit: &CommitId) -> Result<String, Failure> {
        Ok(self.commits[commit].description.clone())
    }

    fn same_patch(&self, sent: &CommitId, current: &CommitId) -> Result<bool, Failure> {
        let onto = &self.commits[&self.parent(current)?].files;
        let mut moved = onto.clone();
        for file in self.diff(sent) {
            if onto.get(&file.path) != file.before.as_ref() {
                return Ok(false);
            }
            match file.after {
                Some(bytes) => moved.insert(file.path, bytes),
                None => moved.remove(&file.path),
            };
        }
        Ok(moved == self.commits[current].files)
    }

    fn has_dir(&self, commit: &CommitId, dir: &str) -> Result<bool, Failure> {
        Ok(dir.is_empty() || self.commits[commit].files.keys().any(|path| path.starts_with(&format!("{dir}/"))))
    }
}

/// A remote that keeps what was pushed, or refuses with the failure a test sets.
#[derive(Default)]
struct Remote {
    pushed: RefCell<Vec<(String, CommitId)>>,
    refuse: RefCell<Option<Failure>>,
}

impl Push for Remote {
    fn push(&self, branch: &str, commit: &CommitId) -> Result<(), Failure> {
        if let Some(failure) = self.refuse.borrow().clone() {
            return Err(failure);
        }
        self.pushed.borrow_mut().push((branch.to_string(), commit.clone()));
        Ok(())
    }
}

/// A host keeping pull requests and comments, and every request that changed them.
#[derive(Default)]
struct Hub {
    pulls: RefCell<Vec<PullRequest>>,
    comments: RefCell<Vec<(PrNumber, String)>>,
    writes: RefCell<Vec<String>>,
}

impl Hub {
    fn get(&self, number: PrNumber) -> PullRequest {
        self.pulls.borrow().iter().find(|pull| pull.number == number).cloned().unwrap()
    }

    fn set_state(&self, number: PrNumber, state: PrState) {
        self.pulls.borrow_mut().iter_mut().find(|pull| pull.number == number).unwrap().state = state;
    }

    fn change(&self, number: PrNumber, what: String, change: impl FnOnce(&mut PullRequest)) -> PullRequest {
        self.writes.borrow_mut().push(what);
        let mut pulls = self.pulls.borrow_mut();
        let pull = pulls.iter_mut().find(|pull| pull.number == number).unwrap();
        change(pull);
        pull.clone()
    }
}

impl Host for Hub {
    fn pull(&self, number: PrNumber) -> Result<PullRequest, Failure> {
        Ok(self.get(number))
    }

    fn pulls_from(&self, head: &str) -> Result<Vec<PullRequest>, Failure> {
        Ok(self.pulls.borrow().iter().rev().filter(|pull| pull.head == head).cloned().collect())
    }

    fn create(&self, new: &NewPull) -> Result<PullRequest, Failure> {
        let number = PrNumber(self.pulls.borrow().len() as u64 + 1);
        let pull = PullRequest {
            number,
            title: new.title.clone(),
            body: new.body.clone(),
            head: new.head.clone(),
            head_commit: CommitId::new(&[0]).unwrap(),
            base: new.base.clone(),
            draft: new.draft,
            state: PrState::Open,
            url: format!("https://host/o/r/pull/{}", number.0),
        };
        self.writes.borrow_mut().push(format!("create {number} {} on {}", new.head, new.base));
        self.pulls.borrow_mut().push(pull.clone());
        Ok(pull)
    }

    fn edit(&self, number: PrNumber, edit: &PullEdit) -> Result<PullRequest, Failure> {
        Ok(self.change(number, format!("edit {number}"), |pull| {
            pull.title = edit.title.clone().unwrap_or_else(|| pull.title.clone());
            pull.body = edit.body.clone().unwrap_or_else(|| pull.body.clone());
        }))
    }

    fn retarget(&self, number: PrNumber, base: &str) -> Result<PullRequest, Failure> {
        Ok(self.change(number, format!("retarget {number} {base}"), |pull| pull.base = base.to_string()))
    }

    fn comment(&self, number: PrNumber, body: &str) -> Result<(), Failure> {
        self.writes.borrow_mut().push(format!("comment {number}"));
        self.comments.borrow_mut().push((number, body.to_string()));
        Ok(())
    }
}

/// A trunk, a remote, a host and this store's records.
struct World {
    history: History,
    remote: Remote,
    hub: Hub,
    records: MemoryRecords,
    protected: Protected,
    trunk: CommitId,
}

fn world() -> World {
    let mut history = History::default();
    let trunk = history.root(&[("src/lib.rs", "lib\n"), ("README", "readme\n")]);
    World {
        history,
        remote: Remote::default(),
        hub: Hub::default(),
        records: MemoryRecords::default(),
        protected: Protected::new("main", &[]),
        trunk,
    }
}

fn id(n: u8) -> ChangeId {
    ChangeId::new(&[n; 8]).unwrap()
}

impl World {
    /// A stack of changes, bottom first, each on the one below and the bottom on `base`: change `n` adds
    /// `src/<n>.rs`, described "Change <n>".
    fn stack_on(&mut self, base: &CommitId, ids: &[u8]) -> Vec<(ChangeId, CommitId)> {
        let mut parent = base.clone();
        let mut changes = vec![];
        for n in ids {
            let path = format!("src/{n}.rs");
            parent = self.history.commit(&parent, &format!("Change {n}\n\nWhy {n}."), &[(&path, Some("x\n"))]);
            changes.push((id(*n), parent.clone()));
        }
        changes
    }

    fn stack(&self, changes: &[(ChangeId, CommitId)]) -> Stack {
        let base_commit = match changes.first() {
            Some((_, commit)) => self.history.parent(commit).unwrap(),
            None => self.trunk.clone(),
        };
        Stack {
            base_branch: "main".into(),
            base_commit,
            changes: changes
                .iter()
                .map(|(id, commit)| Change {
                    id: id.clone(),
                    commit: commit.clone(),
                    parent: self.history.parent(commit).unwrap(),
                    description: self.history.description(commit).unwrap(),
                    conflicts: vec![],
                    description_conflicted: false,
                    markers_left: vec![],
                })
                .collect(),
        }
    }

    fn publish(&mut self, stack: &Stack, options: &Options) -> Result<Vec<Published>, Failure> {
        self.remote.pushed.borrow_mut().clear();
        self.hub.writes.borrow_mut().clear();
        let mut publisher = Publisher {
            remote: "origin",
            protected: &self.protected,
            contents: &self.history,
            push: &self.remote,
            host: &self.hub,
            records: &mut self.records,
        };
        publish(stack, options, &mut publisher)
    }

    fn send(&mut self, changes: &[(ChangeId, CommitId)]) -> Vec<Published> {
        let stack = self.stack(changes);
        self.publish(&stack, &Options::default()).unwrap()
    }

    fn pushed(&self) -> Vec<(String, CommitId)> {
        self.remote.pushed.borrow().clone()
    }

    fn record(&self, change: &ChangeId) -> PublishRecord {
        read(&self.records, &PublishRecord::key_for(change)).unwrap().unwrap()
    }

    fn branch_state(&mut self, branch: &str, state: BranchState, teammate: Option<CommitId>) {
        let change = id(0);
        let record =
            BranchRecord { remote: "origin".into(), branch: branch.into(), change, state, teammate_head: teammate };
        write(&mut self.records, &record).unwrap();
    }
}

fn reasons(published: &[Published]) -> Vec<Option<Reason>> {
    published.iter().map(|p| p.sent).collect()
}

fn refusal(result: Result<Vec<Published>, Failure>) -> Failure {
    result.expect_err("publish refused")
}

#[test]
fn a_first_publish_sends_every_change_each_pull_request_on_the_branch_below() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2, 3]);
    let published = w.send(&changes);

    assert_eq!(reasons(&published), [Some(Reason::First); 3]);
    let names: Vec<String> = changes.iter().map(|(id, c)| first_name(id, &w.history.description(c).unwrap())).collect();
    let bases: Vec<&str> = published.iter().map(|p| p.base.as_str()).collect();
    assert_eq!(bases, ["main", names[0].as_str(), names[1].as_str()]);
    let pushed: Vec<(String, CommitId)> = names.iter().cloned().zip(changes.iter().map(|(_, c)| c.clone())).collect();
    assert_eq!(w.pushed(), pushed, "pushed bottom first");
    let pull = w.hub.get(published[1].pr.unwrap());
    assert_eq!(
        (pull.title.as_str(), pull.body.as_str(), pull.head.as_str()),
        ("Change 2", "Why 2.", names[1].as_str())
    );
    assert_eq!(published[2].url.as_deref(), Some("https://host/o/r/pull/3"));
    for (published, name) in published.iter().zip(&names) {
        let record = w.record(&published.change);
        assert_eq!((&record.branch, record.pr), (name, published.pr));
        let branch: BranchRecord = read(&w.records, &BranchRecord::key_for("origin", name)).unwrap().unwrap();
        assert_eq!(branch.state, BranchState::Published);
    }
}

#[test]
fn nothing_is_sent_when_nothing_changed_nor_when_only_trunk_moved_under_the_stack() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    w.send(&changes);

    assert_eq!(reasons(&w.send(&changes)), [None, None]);
    assert!(w.pushed().is_empty() && w.hub.writes.borrow().is_empty());

    let moved = w.history.commit(&trunk, "Trunk moves", &[("README", Some("new readme\n"))]);
    let bottom = w.history.rebase(&changes[0].1, &moved);
    let top = w.history.rebase(&changes[1].1, &bottom);
    let rebased = [(id(1), bottom), (id(2), top)];
    let published = w.send(&rebased);
    assert_eq!(reasons(&published), [None, None], "trunk moving is not a change of ours");
    assert!(w.pushed().is_empty() && w.hub.writes.borrow().is_empty());
    assert_eq!(published[0].head, changes[0].1, "the branch still holds what was sent");
}

#[test]
fn an_edited_change_is_sent_and_every_change_above_moves_onto_it() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2, 3]);
    w.send(&changes);

    let middle = w.history.amend(&changes[1].1, &[("src/2.rs", Some("better\n"))]);
    let top = w.history.rebase(&changes[2].1, &middle);
    let edited = [changes[0].clone(), (id(2), middle.clone()), (id(3), top.clone())];
    let published = w.send(&edited);

    assert_eq!(reasons(&published), [None, Some(Reason::Edited), Some(Reason::ParentSent)]);
    let pushed: Vec<CommitId> = w.pushed().into_iter().map(|(_, c)| c).collect();
    assert_eq!(pushed, [middle, top]);
    assert!(w.hub.writes.borrow().is_empty(), "titles and bases are unchanged: {:?}", w.hub.writes.borrow());
}

#[test]
fn a_new_description_is_an_edit_and_updates_the_pull_request() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let published = w.send(&changes);

    let described = w.history.describe(&changes[0].1, "Change 1, renamed\n\nA better why.");
    let again = w.send(&[(id(1), described)]);
    assert_eq!(reasons(&again), [Some(Reason::Edited)]);
    assert_eq!(again[0].branch, published[0].branch, "a branch is named once");
    let pull = w.hub.get(published[0].pr.unwrap());
    assert_eq!((pull.title.as_str(), pull.body.as_str()), ("Change 1, renamed", "A better why."));
    assert_eq!(*w.hub.writes.borrow(), [format!("edit {}", pull.number)]);
}

#[test]
fn a_change_above_sitting_on_an_unsent_version_below_sends_that_version_too() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    w.send(&changes);

    let moved = w.history.commit(&trunk, "Trunk moves", &[("README", Some("new\n"))]);
    let bottom = w.history.rebase(&changes[0].1, &moved);
    let top = w.history.rebase(&changes[1].1, &bottom);
    let top = w.history.amend(&top, &[("src/2.rs", Some("edited\n"))]);
    let published = w.send(&[(id(1), bottom), (id(2), top)]);
    assert_eq!(reasons(&published), [Some(Reason::BelowSent), Some(Reason::Edited)]);
}

#[test]
fn rebase_sends_every_change_and_a_conflict_resolved_since_counts_as_an_edit() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    w.send(&changes);
    let rebased = w.publish(&w.stack(&changes), &Options { rebase: true, ..Options::default() }).unwrap();
    assert_eq!(reasons(&rebased), [Some(Reason::Rebase); 2]);
    assert_eq!(w.pushed().len(), 0, "the branches already hold these commits");

    // Trunk changed the file the change edits; the change now holds the resolution, which no longer is the patch sent.
    let mut w = world();
    let trunk = w.trunk.clone();
    let edit = w.history.commit(&trunk, "Edit lib\n\nWhy.", &[("src/lib.rs", Some("mine\n"))]);
    w.send(&[(id(1), edit)]);
    let moved = w.history.commit(&trunk, "Trunk", &[("src/lib.rs", Some("theirs\n"))]);
    let resolved = w.history.commit(&moved, "Edit lib\n\nWhy.", &[("src/lib.rs", Some("mine and theirs\n"))]);
    assert_eq!(reasons(&w.send(&[(id(1), resolved)])), [Some(Reason::Edited)]);
}

#[test]
fn a_change_whose_change_below_landed_is_sent_onto_trunk_and_its_pull_request_retargeted() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    let published = w.send(&changes);

    let landed = w.history.rebase(&changes[0].1, &trunk);
    let top = w.history.rebase(&changes[1].1, &landed);
    let after = w.send(&[(id(2), top)]);
    assert_eq!(reasons(&after), [Some(Reason::BaseChanged)]);
    assert_eq!(after[0].base, "main");
    let number = published[1].pr.unwrap();
    assert_eq!(w.hub.get(number).base, "main");
    assert_eq!(*w.hub.writes.borrow(), [format!("retarget {number} main")]);
}

#[test]
fn a_publish_cut_short_before_its_pull_request_opens_it_next_time_and_never_twice() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let branch = first_name(&id(1), "Change 1");
    let record = PublishRecord {
        change: id(1),
        remote: "origin".into(),
        branch: branch.clone(),
        sent: changes[0].1.clone(),
        base: "main".into(),
        pr: None,
    };
    write(&mut w.records, &record).unwrap();
    let new =
        NewPull { title: "Change 1".into(), body: "Why 1.".into(), head: branch, base: "main".into(), draft: false };
    w.hub.create(&new).unwrap();

    let published = w.send(&changes);
    assert_eq!((published[0].sent, published[0].pr), (Some(Reason::First), Some(PrNumber(1))));
    assert!(w.pushed().is_empty(), "the branch already holds the change");
    assert!(w.hub.writes.borrow().is_empty() && w.hub.pulls.borrow().len() == 1);
}

#[test]
fn a_conflicted_change_refuses_the_whole_stack_above_it_too() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    let mut stack = w.stack(&changes);
    stack.changes[0].conflicts = vec!["src/lib.rs".into()];
    let failure = refusal(w.publish(&stack, &Options::default()));
    assert_eq!(failure.rule, Rule::Conflict);
    assert!(failure.message.contains("the 1 above it carry it"), "{}", failure.message);
    assert_eq!(failure.next, [Next::loom_vcs(&["resolve", "--list"])]);

    let mut stack = w.stack(&changes);
    stack.changes[1].description_conflicted = true;
    let failure = refusal(w.publish(&stack, &Options::default()));
    assert_eq!(failure.rule, Rule::Conflict);
    assert_eq!(failure.next, [Next::loom_vcs(&["describe", &letters(&id(2))])]);

    let mut stack = w.stack(&changes);
    stack.changes[1].markers_left = vec!["src/2.rs".into()];
    let failure = refusal(w.publish(&stack, &Options::default()));
    assert_eq!(failure.rule, Rule::MarkersLeft);
    assert_eq!(failure.next, [Next::loom_vcs(&["resolve", "--confirm", "src/2.rs"])]);
    assert!(w.pushed().is_empty() && w.hub.writes.borrow().is_empty());
}

#[test]
fn a_change_without_a_description_is_refused_before_anything_is_pushed() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let mut changes = w.stack_on(&trunk, &[1, 2]);
    changes[1].1 = w.history.describe(&changes[1].1, "  \n");
    let failure = refusal(w.publish(&w.stack(&changes), &Options::default()));
    assert_eq!(failure.rule, Rule::NoDescription);
    assert_eq!(failure.next, [Next::loom_vcs(&["describe", &letters(&id(2))])]);
    assert!(w.pushed().is_empty(), "the bottom change was not pushed either");
}

/// A fake credential, put together at run time so no source file holds one.
fn fake_token() -> String {
    format!("{}{}", ["gh", "p_"].concat(), "Ab3".repeat(12))
}

#[test]
fn a_secret_in_what_goes_out_is_refused_and_one_already_on_trunk_is_not_judged() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let line = format!("const T: &str = \"{}\";\n", fake_token());
    let leaking = w.history.commit(&trunk, "Add config", &[("src/config.rs", Some(&line))]);
    let failure = refusal(w.publish(&w.stack(&[(id(1), leaking)]), &Options::default()));
    assert_eq!(failure.rule, Rule::Secret);
    assert!(
        failure.message.contains("src/config.rs") && !failure.message.contains(&fake_token()),
        "{}",
        failure.message
    );

    let env = w.history.commit(&trunk, "Add env", &[("src/.env", Some("A=1\n"))]);
    assert_eq!(refusal(w.publish(&w.stack(&[(id(1), env)]), &Options::default())).rule, Rule::Secret);

    let on_trunk = w.history.commit(&trunk, "Trunk", &[("src/config.rs", Some(&line))]);
    w.trunk = on_trunk.clone();
    let near = w.history.commit(&on_trunk, "Near", &[("src/config.rs", Some(&format!("{line}// more\n")))]);
    assert!(w.publish(&w.stack(&[(id(1), near)]), &Options::default()).is_ok());
    assert!(w.pushed().len() == 1);
}

#[test]
fn files_in_a_directory_the_base_lacks_need_new_and_new_names_them() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let files = [("tools/gen/main.rs", Some("x\n")), ("tools/gen/lib.rs", Some("y\n")), ("docs/a.md", Some("z\n"))];
    let adding = w.history.commit(&trunk, "Tools", &files);
    let stack = w.stack(&[(id(1), adding)]);
    let failure = refusal(w.publish(&stack, &Options::default()));
    assert_eq!(failure.rule, Rule::NewPath);
    assert_eq!(failure.next, [Next::loom_vcs(&["publish", "--new", "docs", "--new", "tools/gen"])]);

    let partly = Options { new_paths: vec!["tools/".into()], ..Options::default() };
    assert_eq!(refusal(w.publish(&stack, &partly)).next, [Next::loom_vcs(&["publish", "--new", "docs"])]);
    let all = Options { new_paths: vec!["tools".into(), "docs/a.md".into()], ..Options::default() };
    assert!(w.publish(&stack, &all).is_ok());

    let in_root = w.history.commit(&trunk, "Root file", &[("NOTICE", Some("n\n")), ("src/new.rs", Some("n\n"))]);
    assert!(w.publish(&w.stack(&[(id(2), in_root)]), &Options::default()).is_ok(), "the base has both directories");
}

#[test]
fn a_protected_branch_is_never_pushed() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let name = first_name(&id(1), "Change 1");
    w.protected = Protected::new("main", std::slice::from_ref(&name));
    let failure = refusal(w.publish(&w.stack(&changes), &Options::default()));
    assert_eq!(failure.rule, Rule::Protected);
    assert!(failure.message.contains(&name) && w.pushed().is_empty());
}

#[test]
fn a_push_the_remote_refuses_on_its_lease_keeps_the_record_of_what_was_sent() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    w.send(&changes);
    let sent = w.record(&id(1));

    let edited = w.history.commit(&trunk, "Change 1\n\nWhy 1.", &[("src/1.rs", Some("edited\n"))]);
    let lease = Failure::new(Rule::Lease, "moved").with_next(Next::loom_vcs(&["sync"]));
    *w.remote.refuse.borrow_mut() = Some(lease.clone());
    assert_eq!(refusal(w.publish(&w.stack(&[(id(1), edited)]), &Options::default())), lease);
    assert_eq!(w.record(&id(1)), sent);
}

#[test]
fn a_branch_a_teammate_pushed_to_is_theirs_until_taken_in_or_left_for_a_fresh_one() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let published = w.send(&changes);
    let teammate = CommitId::new(&[0xee]).unwrap();
    w.branch_state(&published[0].branch, BranchState::Shared, Some(teammate.clone()));

    let failure = refusal(w.publish(&w.stack(&changes), &Options::default()));
    assert_eq!(failure.rule, Rule::SharedBranch);
    assert!(failure.rule.needs_owner());
    let restore = ["restore", "--from", &crate::lanes::ids::hex(teammate.as_bytes()), "--base"];
    let sent = crate::lanes::ids::hex(changes[0].1.as_bytes());
    assert_eq!(
        failure.next,
        [
            Next::loom_vcs(&[restore.as_slice(), &[sent.as_str()]].concat()),
            Next::loom_vcs(&["publish", "--new-branch"])
        ]
    );
}

#[test]
fn a_closed_pull_request_or_deleted_branch_gets_a_fresh_branch_that_links_it_and_the_old_one_stays_closed() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1, 2]);
    let published = w.send(&changes);
    let old = published[0].pr.unwrap();
    w.hub.set_state(old, PrState::Closed);

    let failure = refusal(w.publish(&w.stack(&changes), &Options::default()));
    assert_eq!(
        (failure.rule, failure.next.clone()),
        (Rule::PrClosed, vec![Next::loom_vcs(&["publish", "--new-branch"])])
    );

    let renewed = w.publish(&w.stack(&changes), &Options { new_branch: true, ..Options::default() }).unwrap();
    let fresh = format!("{}-2", published[0].branch);
    assert_eq!(renewed[0].branch, fresh);
    assert_eq!((renewed[0].sent, renewed[0].supersedes), (Some(Reason::NewBranch), Some(old)));
    assert_eq!(renewed[1].base, fresh, "the change above moves onto the fresh branch");
    assert_eq!(renewed[1].branch, published[1].branch);
    let new = w.hub.get(renewed[0].pr.unwrap());
    assert_eq!(new.body, format!("Why 1.\n\nSupersedes {old}."));
    assert_eq!(*w.hub.comments.borrow(), [(old, format!("Superseded by {}.", new.number))]);
    assert_eq!(w.hub.get(old).state, PrState::Closed, "never reopened");
    assert!(
        !w.hub.writes.borrow().iter().any(|write| write.starts_with(&format!("edit {old}"))),
        "the old one is untouched"
    );
    assert_eq!(w.pushed()[0], (fresh, changes[0].1.clone()));

    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let published = w.send(&changes);
    w.branch_state(&published[0].branch, BranchState::Orphaned, None);
    assert_eq!(refusal(w.publish(&w.stack(&changes), &Options::default())).rule, Rule::BranchOrphaned);
}

#[test]
fn a_landed_change_waits_for_sync_and_new_branch_with_nothing_to_renew_is_refused() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let published = w.send(&changes);
    let renew = Options { new_branch: true, ..Options::default() };
    assert_eq!(refusal(w.publish(&w.stack(&changes), &renew)).rule, Rule::Usage);

    w.hub.set_state(published[0].pr.unwrap(), PrState::Merged { commit: changes[0].1.clone() });
    for options in [Options::default(), renew] {
        let failure = refusal(w.publish(&w.stack(&changes), &options));
        assert_eq!((failure.rule, failure.next), (Rule::Lease, vec![Next::loom_vcs(&["sync"])]));
    }
}

#[test]
fn a_copy_behind_its_change_publishes_nothing() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let behind = Options { files_behind: 2, ..Options::default() };
    let failure = refusal(w.publish(&w.stack(&changes), &behind));
    assert_eq!((failure.rule, failure.next), (Rule::CopyBehind, vec![Next::loom_vcs(&["update"])]));
}

#[test]
fn draft_opens_new_pull_requests_as_drafts() {
    let mut w = world();
    let trunk = w.trunk.clone();
    let changes = w.stack_on(&trunk, &[1]);
    let published = w.publish(&w.stack(&changes), &Options { draft: true, ..Options::default() }).unwrap();
    assert!(w.hub.get(published[0].pr.unwrap()).draft);
}
