//! The scope lock of the process-compose provider over the operating system's host.

use std::sync::mpsc;
use std::time::Duration;

use winter_workspace_core::{OsProviderHost, PcScope, pc_take_lock};
use winter_workspace_test_support::TempTree;

#[path = "support/in_process.rs"]
mod in_process;

use in_process::RefusingHttp;

fn tree_with_scopes() -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    for scope in ["alpha", "beta"] {
        std::fs::create_dir_all(tree.root().join("workspace").join(scope)).expect("scope root");
    }
    tree
}

#[test]
fn a_second_lock_of_one_scope_waits_for_the_first_guard() {
    let tree = tree_with_scopes();
    let root = tree.root().join("workspace");
    let host = OsProviderHost::new(
        root.clone(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let scope = PcScope::of(&root, "alpha");
    let guard = pc_take_lock(&scope, &host).expect("first lock");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (locked_tx, locked_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        ready_tx.send(()).expect("announce attempt");
        let host = OsProviderHost::new(
            root.clone(),
            "/opt/winter/bin/winter-workspace".into(),
            &RefusingHttp,
        );
        let _guard = pc_take_lock(&PcScope::of(&root, "alpha"), &host).expect("second lock");
        locked_tx.send(()).expect("announce acquired lock");
    });
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("waiter ready");
    assert_eq!(
        locked_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the second lock must not return while the first is held"
    );
    drop(guard);
    locked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dropping the first guard releases the lock");
    waiter.join().expect("lock waiter");
}

#[test]
fn locks_of_two_scopes_do_not_block_each_other() {
    let tree = tree_with_scopes();
    let root = tree.root().join("workspace");
    let host = OsProviderHost::new(
        root.clone(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let _alpha = pc_take_lock(&PcScope::of(&root, "alpha"), &host).expect("alpha");
    let (done_tx, done_rx) = mpsc::channel();
    let other = std::thread::spawn(move || {
        let host = OsProviderHost::new(
            root.clone(),
            "/opt/winter/bin/winter-workspace".into(),
            &RefusingHttp,
        );
        let _beta = pc_take_lock(&PcScope::of(&root, "beta"), &host).expect("beta");
        done_tx.send(()).expect("announce");
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("another scope's lock is free");
    other.join().expect("beta locker");
}
