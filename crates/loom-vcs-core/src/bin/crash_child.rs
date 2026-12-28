//! A child process for crash tests: runs one engine action and is killed at the kill point named in
//! `LOOM_VCS_KILL_AT` (built only with the `test-fault` feature).
//!
//! Usage: loom-vcs-crash-child <git> <store> <wc-name> <wc-path> <action> [args...]
//!   snapshot                  snapshot the working copy
//!   write-snapshot <f> <text> write a file into the working copy, then snapshot
//!   update                    bring the working copy's files up to date with its change
//!   describe <text>           describe the working copy's change
//!   add [parent]              make the working copy, on a commit (the root commit when none is given)
//!   edit <commit>             make the working copy, editing an existing change
//!   init                      make the store (which must not exist yet) instead of opening it
//!   fold                      fold the store's keep refs into its archive chain
//!   maintain                  fold past the bound and pack loose objects
//!   bundle-import <file>      import the changes of a bundle
//!   fetch <remote> <url>      fetch every branch of a remote
//!   push <remote> <url> <branch> <commit>  push a commit to a branch
//!   import <git> <ref> <bm>   import a ref from a git repository as bookmark <bm>
//!   write <parent> <f> <text> write a file on a commit, as a change of its own
//!   rebase <change> <commit>  rebase a change (and its descendants) onto a commit
//!   records <n>               publish n records-only writes, each handing out one more number
//!   carry <change> <f> <text> save a file into a change through the lanes history, restacking what is above it
//!   hook-save <change> <f> <text>
//!                             carry as a hook saves: append to the journal in <wc-path>, read it, open the store
//!                             within the hook's budget, carry, then clear what was read
//!   sweep                     sweep the records' nodes
//!   journal-append <path> [boot]
//!                             append a path of generation 1 to the save journal in <store>, a plain directory,
//!                             read in the boot named, or the machine's
//!   journal-open [boot]       print where the read ended
//!   journal-clear <through> [boot]
//!                             clear what the read that ended at <through> saw

use std::path::Path;
use std::time::{Duration, Instant};

use loom_vcs_core::engine::{BackendKind, Identity, JjHistory, Provenance, Repo, Rev, StoreOptions};
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::history::{Carry, ChangeTree, Edit, File, History as _, Published};
use loom_vcs_core::lanes::ids::{ChangeId, GenId};
use loom_vcs_core::lanes::journal::{FileJournal, Journal as _};
use loom_vcs_core::network::Network;

/// How long a hook's save waits, for the journal and for the store.
const HOOK_BUDGET: Duration = Duration::from_secs(2);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, _kind, store, wc, wc_path, action, rest @ ..] = args.as_slice() else {
        eprintln!("usage: loom-vcs-crash-child <git> <store> <wc-name> <wc-path> <action> [args...]");
        std::process::exit(2);
    };
    let opts = StoreOptions {
        identity: Identity { name: "Crash Child".into(), email: "child@example.com".into() },
        fixed_time: Some("2026-01-02T03:04:05Z".into()),
        id_seed: None,
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    };
    if let Some(journaled) = journal(Path::new(store), action, rest) {
        if let Err(e) = journaled {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if action == "init" {
        if let Err(e) = Repo::init(Path::new(store), BackendKind::Git, &opts) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let prov: Provenance = [("loom-vcs.via".to_string(), "crash-child".to_string())].into();
    if let ("hook-save", [change, file, text]) = (action.as_str(), rest) {
        // A hook's save: its journal, in the directory named as the copy's path, around the carry.
        let until = Instant::now() + HOOK_BUDGET;
        let mut journal = FileJournal::at(Path::new(wc_path)).until(Some(until));
        let dirty = Dirty::Paths([Touched { generation: GenId(1), path: file.clone() }].into());
        journal.append(&dirty).expect("appending to the journal");
        let read = journal.open().expect("reading the journal");
        let store = Repo::open_within(Path::new(store), &opts, HOOK_BUDGET).expect("opening the store");
        carry(store, prov, change, file, text);
        journal.clear_through(&read.through).expect("clearing the journal");
        return;
    }
    let store = Repo::open(Path::new(store), &opts).expect("opening the store");
    if let ("carry", [change, file, text]) = (action.as_str(), rest) {
        carry(store, prov, change, file, text);
        return;
    }
    if let ("records", [n]) = (action.as_str(), rest) {
        let mut history = JjHistory::new(store, Default::default());
        for _ in 0..n.parse::<u32>().expect("a count") {
            loop {
                let head = history.head().expect("reading the head");
                let mut lanes = head.lanes;
                lanes.allocate();
                let edit = Edit { lanes, carries: vec![], backups: vec![] };
                if let Published::Done(_) = history.publish(&head, edit).expect("publishing") {
                    break;
                }
            }
        }
        return;
    }
    let wc_path = Path::new(wc_path);
    let result = match (action.as_str(), rest) {
        ("snapshot", []) => store.snapshot(wc, wc_path, &prov).map(|_| ()),
        ("update", []) => store.update(wc, wc_path, &prov).map(|_| ()),
        ("write-snapshot", [file, text]) => {
            std::fs::write(wc_path.join(file), text).expect("writing the file");
            store.snapshot(wc, wc_path, &prov).map(|_| ())
        }
        ("describe", [text]) => store.describe(wc, text, &prov).map(|_| ()),
        ("add", []) => store.add_working_copy(wc, wc_path, None, &prov).map(|_| ()),
        ("add", [parent]) => store.add_working_copy(wc, wc_path, Some(&Rev::Commit(parent)), &prov).map(|_| ()),
        ("edit", [commit]) => store.edit_working_copy(wc, wc_path, &Rev::Commit(commit), &prov).map(|_| ()),
        ("fold", []) => store.fold_keep_refs().map(|_| ()),
        ("sweep", []) => store.sweep().map(|_| ()),
        ("maintain", []) => store.maintain().map(|_| ()),
        ("bundle-import", [file]) => store.bundle_import(Path::new(file), &prov).map(|_| ()),
        ("fetch", [remote, url]) => store.fetch(remote, url, &prov).map(|_| ()),
        ("push", [remote, url, branch, commit]) => {
            store.push(remote, url, branch, &Rev::Commit(commit), &[], &prov).map(|_| ())
        }
        ("import", [git, git_ref, bookmark]) => {
            store.import_git_ref(Path::new(git), git_ref, bookmark, &prov).map(|_| ())
        }
        ("write", [parent, file, text]) => {
            store.write_change(&Rev::Commit(parent), &[(file, Some(text.as_bytes()))], "child", &prov).map(|_| ())
        }
        ("rebase", [change, onto]) => store.rebase(&Rev::Change(change), &Rev::Commit(onto), &prov).map(|_| ()),
        _ => {
            eprintln!("unknown action {action} {rest:?}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// Writes `text` to `file` in the change, as a lane save's publish does, until a publish lands.
fn carry(store: Repo, prov: Provenance, change: &str, file: &str, text: &str) {
    let letters = jj_lib::backend::ChangeId::try_from_reverse_hex(change).expect("a change id");
    let letters = jj_lib::object_id::ObjectId::as_bytes(&letters);
    let change = ChangeId::new(letters).expect("a change id");
    let mut history = JjHistory::new(store, prov);
    loop {
        let head = history.head().expect("reading the head");
        let Ok(ChangeTree::One(base)) = history.change_tree(&head, &change) else {
            eprintln!("the change has no one commit to save into");
            std::process::exit(1);
        };
        let edits = [(file.to_string(), Some(File::normal(text.as_bytes())))];
        let captured = history.trees_mut().edit(&base, &edits).expect("writing the tree");
        let carry = Carry { change: change.clone(), base, captured };
        let edit = Edit { lanes: head.lanes, carries: vec![carry], backups: vec![] };
        if let Published::Done(_) = history.publish(&head, edit).expect("publishing") {
            return;
        }
    }
}

/// The journal actions, which need no store.
fn journal(dir: &Path, action: &str, rest: &[String]) -> Option<loom_vcs_core::Result<()>> {
    let in_boot = |boot: &[String]| match boot {
        [boot] => FileJournal::in_boot(dir, boot.as_bytes()),
        _ => FileJournal::at(dir),
    };
    Some(match (action, rest) {
        ("journal-append", [path, boot @ ..]) if boot.len() <= 1 => {
            in_boot(boot).append(&Dirty::Paths([Touched { generation: GenId(1), path: path.clone() }].into()))
        }
        ("journal-open", boot) if boot.len() <= 1 => in_boot(boot).open().map(|open| println!("{}", open.through)),
        ("journal-clear", [through, boot @ ..]) if boot.len() <= 1 => {
            in_boot(boot).clear_through(&through.parse().expect("where a read ended"))
        }
        _ => return None,
    })
}
