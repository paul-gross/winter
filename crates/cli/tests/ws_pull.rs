//! `ws pull` through the built binary: two processes at once over one project, whose environments share one
//! git store.

use std::path::{Path, PathBuf};
use std::thread;

use winter_workspace_test_support::{
    CommitSpec, Exit, Git, Observation, TempTree, WorkspaceBuilder, invoke,
};

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n";

const WORKTREES: [&str; 2] = ["alpha/api", "beta/api"];

/// How many times the two processes are started, each time with a new commit to integrate.
const ROUNDS: usize = 12;

fn commit(message: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(message.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

/// A workspace of the project `api`, with a worktree in `alpha` and `beta` that tracks `origin/main`.
fn fixture() -> (TempTree, PathBuf) {
    let tree = TempTree::new().expect("an isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .seeded_project("api", &["alpha", "beta"])
        .build()
        .expect("a workspace")
        .root;
    let git = Git::new(&tree).expect("git");
    for worktree in WORKTREES {
        git.run(
            &root.join(worktree),
            &["branch", "--quiet", "--set-upstream-to=origin/main"],
        )
        .expect("an upstream");
    }
    (tree, root)
}

fn pull(tree: &TempTree) -> Observation {
    let mut invocation = tree.invocation(Path::new(env!("CARGO_BIN_EXE_winter-workspace")));
    invocation.args = ["ws", "pull", "--json"].map(Into::into).into();
    invoke(invocation).expect("an observation")
}

/// What git says of a lock another process holds, or of a ref another process moved under it.
const LOCK_CAUSES: [&str; 2] = [".lock': File exists", "cannot lock ref 'HEAD': is at "];

/// The part of `stderr` that tells of the call that failed in the checkout `worktree`: from the line of its
/// working directory to the next error.
fn cause_of<'s>(stderr: &'s str, worktree: &str) -> &'s str {
    let start = stderr
        .find(&format!("/{worktree}\n  exit "))
        .unwrap_or_else(|| panic!("no cause of {worktree}: {stderr}"));
    let cause = &stderr[start..];
    cause
        .find(" failed for api\n")
        .map_or(cause, |end| &cause[..end])
}

/// Checks one process: each target ended integrated, or as an error that git's lock caused. Answers whether
/// nothing failed.
fn check(observed: &Observation) -> bool {
    let stderr = String::from_utf8_lossy(&observed.stderr);
    let stdout = String::from_utf8_lossy(&observed.stdout);
    let having = |field: &'static str| stdout.lines().filter(move |line| line.contains(field));
    let targets: Vec<&str> = having(r#""type":"repo_synced""#).collect();
    assert_eq!(targets.len(), WORKTREES.len(), "{observed:?}");
    let mut failed = having(r#""type":"refresh_failed""#).next().is_some();
    for target in targets {
        let ended = |result: &str| target.contains(&format!(r#""result":"{result}""#));
        if ended("error") {
            failed = true;
            let env = if target.contains(r#""scope":"alpha""#) {
                "alpha"
            } else {
                "beta"
            };
            let told = cause_of(&stderr, &format!("{env}/api"));
            assert!(
                LOCK_CAUSES.iter().any(|cause| told.contains(cause)),
                "{observed:?}"
            );
        } else {
            assert!(
                ended("fast_forwarded") || ended("up_to_date"),
                "{target}: {observed:?}"
            );
        }
    }
    assert_eq!(observed.exit, Exit::Code(i32::from(failed)), "{observed:?}");
    !failed
}

#[test]
fn two_pulls_at_once_end_each_target_integrated_or_failed_by_a_lock() {
    let (tree, root) = fixture();
    let git = Git::new(&tree).expect("git");

    for round in 0..ROUNDS {
        let pushed = git
            .push_to_remote("api", &commit(&format!("round-{round}")))
            .expect("a commit");

        let observed = thread::scope(|scope| {
            let other = scope.spawn(|| pull(&tree));
            let one = pull(&tree);
            [one, other.join().expect("a process")]
        });

        let clean = observed.iter().map(check).filter(|clean| *clean).count();
        if clean == observed.len() {
            for worktree in WORKTREES {
                let head = git
                    .run(&root.join(worktree), &["rev-parse", "HEAD"])
                    .expect("a head");
                assert_eq!(head.trim(), pushed, "{worktree}: {observed:?}");
            }
        }
    }
}
