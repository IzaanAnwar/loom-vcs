//! The store's one commit point and its locks, across processes: writers that race never lose a write, a waiter can
//! name who it waits for, and what needs the store alone runs only when nobody has it open.

#![cfg(feature = "test-fault")]

mod common;

use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use common::{Env, prov};
use loom_vcs_core::Error;
use loom_vcs_core::engine::{BackendKind, Holder, JjHistory, Repo, Rev};
use loom_vcs_core::lanes::history::History as _;

/// Taken by every test here that starts processes. A child started by fork shares the parent's open files, and with
/// them its locks, until it runs its program; a test that needs a store alone would meet another test's child holding
/// it open for that moment.
static SPAWNING: Mutex<()> = Mutex::new(());

fn spawning() -> std::sync::MutexGuard<'static, ()> {
    SPAWNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn version(history: &JjHistory) -> u64 {
    u64::from_be_bytes(history.head().unwrap().op.as_bytes()[..8].try_into().unwrap())
}

/// Processes racing to write: each write lands once, and the lock's record is always whole, naming one of them, or
/// names nobody when a read meets a write.
#[test]
fn racing_writers_lose_no_write_and_the_lock_record_never_names_a_stranger() {
    let _spawning = spawning();
    let env = Env::new(BackendKind::Git);
    let root = env.store.root().to_path_buf();
    let before = version(&JjHistory::new(env.reopen(), Default::default()));
    let (writers, each) = (6, 15);
    let children: Vec<_> = (0..writers)
        .map(|_| {
            Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
                .args(["git", &root.display().to_string(), "-", "-", "records", &each.to_string()])
                .spawn()
                .unwrap()
        })
        .collect();
    let pids: Vec<u32> = children.iter().map(|c| c.id()).collect();
    let (mut whole, mut torn) = (0, 0);
    let mut children = children;
    while children.iter_mut().any(|c| c.try_wait().unwrap().is_none()) {
        match Holder::of_store(&root).map(|holder| holder.pid) {
            Some(pid) => {
                assert!(pids.contains(&pid), "the record names process {pid}, which is none of the writers");
                whole += 1;
            }
            None => torn += 1,
        }
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        version(&JjHistory::new(env.reopen(), Default::default())),
        before + writers * each,
        "every write landed once"
    );
    assert!(whole > 0, "a record was read whole ({torn} reads met a write or no record)");
}

#[test]
fn a_writer_that_waits_for_the_store_lock_is_told_who_holds_it() {
    let _spawning = spawning();
    let env = Env::new(BackendKind::Git);
    let mut holding = JjHistory::new(env.reopen(), Default::default());
    let held = holding.lock_publisher().unwrap();
    let (told, heard) = mpsc::channel();
    let mut waiter = env.reopen();
    waiter.on_wait(Arc::new(move |holder: Option<&Holder>| told.send(holder.cloned()).unwrap()));
    std::thread::scope(|scope| {
        // Dropped if the test fails here, so the writer is not left waiting forever.
        let held = held;
        let writing = scope.spawn(|| {
            let root = waiter.root_commit_id();
            waiter.write_change(&Rev::Commit(&root), &[("f", Some(b"x"))], "x", &prov("a")).unwrap()
        });
        let told = heard.recv_timeout(Duration::from_secs(60)).expect("the writer was told it waits");
        let holder = told.expect("the holder's record");
        assert_eq!(holder.pid, std::process::id());
        drop(held);
        writing.join().unwrap();
    });
}

/// Removing what nothing names needs the store still: it is refused while anyone has the store open, naming them,
/// and runs once nobody has; a record left by a process that died is not a holder.
#[test]
fn the_store_alone_is_refused_while_open_elsewhere_naming_who_and_given_once_nobody_has_it() {
    let _spawning = spawning();
    let env = Env::new(BackendKind::Git);
    let root = env.store.root().to_path_buf();
    std::fs::write(root.join("open.d").join("1.0"), b"").unwrap();
    let Err(Error::Busy(who)) = Repo::open_alone(&root, &common::opts(1)) else { panic!("not refused as busy") };
    assert!(who.contains(&format!("process {}", std::process::id())), "{who}");
    assert!(!root.join("open.d").join("1.0").exists(), "a record nobody holds is gone");
    let Env { dir, store } = env;
    drop(store);
    let alone = Repo::open_alone(&root, &common::opts(1)).unwrap();
    assert!(matches!(Repo::open_alone(&root, &common::opts(1)), Err(Error::Busy(_))));
    drop(alone);
    Repo::open(&root, &common::opts(1)).unwrap();
    drop(dir);
}
