//! The written-out branch-name test of the environment name rule, held against the host's git.

use std::mem::discriminant;

use winter_workspace_core::{BranchFault, EnvNameError, Reserved, check};
use winter_workspace_test_support::{Git, GitError, TempTree};

/// One-component names that do not start with `.`: each reaches the branch-name test of the rule.
const NAMES: &[&str] = &[
    "alpha",
    "feature-1",
    "caf\u{e9}",
    "a\u{85}b",
    "a]",
    "a{b",
    "a@",
    "@a",
    "a@b",
    "head",
    "Head",
    "FETCH_HEAD",
    "a.lockx",
    "a.LOCK",
    "a.lock.b",
    "a-",
    "a..b",
    "a..",
    "a b",
    "a\tb",
    "a\nb",
    "a\u{1}b",
    "a\u{7f}b",
    "a~b",
    "a^b",
    "a:b",
    "a?b",
    "a*b",
    "a[b",
    "a\\b",
    "a@{b",
    "a.",
    "a.lock",
    "-",
    "-a",
    "--",
    "HEAD",
];

fn fault(name: &str) -> Option<BranchFault> {
    let reserved = Reserved {
        standalones: Vec::new(),
    };
    match check(name, &reserved) {
        Ok(()) => None,
        Err(EnvNameError::NotABranchName { fault, .. }) => Some(fault),
        Err(other) => panic!("{name:?} does not reach the branch-name test: {other}"),
    }
}

fn git_accepts(tree: &TempTree, name: &str) -> bool {
    let git = Git::new(tree).expect("git");
    match git.run(
        &tree.root().join("workspace"),
        &["check-ref-format", "--branch", name],
    ) {
        Ok(_) => true,
        Err(GitError::Failed { .. }) => false,
        Err(other) => panic!("git gave no answer for {name:?}: {other}"),
    }
}

#[test]
fn the_branch_name_answer_agrees_with_git() {
    let tree = TempTree::new().expect("an isolated tree");

    for name in NAMES {
        assert_eq!(
            fault(name).is_none(),
            git_accepts(&tree, name),
            "{name:?}: {:?}",
            fault(name)
        );
    }
}

/// `@` is the one name the rule refuses and git accepts, so it is held apart from the names above.
#[test]
fn a_lone_at_is_refused_though_git_accepts_it() {
    let tree = TempTree::new().expect("an isolated tree");

    assert!(git_accepts(&tree, "@"));
    assert_eq!(fault("@"), Some(BranchFault::LoneAt));
}

#[test]
fn the_names_held_against_git_cover_every_other_fault() {
    let found: Vec<_> = NAMES.iter().filter_map(|name| fault(name)).collect();
    let expected = [
        BranchFault::DoubleDot,
        BranchFault::Forbidden { c: ' ' },
        BranchFault::AtBrace,
        BranchFault::TrailingDot,
        BranchFault::LockSuffix,
        BranchFault::LeadingDash,
        BranchFault::Head,
    ];

    for fault in expected {
        assert!(
            found
                .iter()
                .any(|f| discriminant(f) == discriminant(&fault)),
            "no name holds {fault:?}"
        );
    }
}
