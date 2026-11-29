//! The reads and the write of a worktree's tracking, run against the host's git in fixture repositories.

use std::path::PathBuf;

use winter_workspace_core::{
    GitFailure, GitOperation, OsPrograms, RepoMessage, head_branch, set_upstream, setting, tracking,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

#[path = "support/failures.rs"]
mod failures;
#[path = "support/programs.rs"]
mod programs;
use failures::failed_operation;

struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    clone: PathBuf,
}

/// A clone of a remote that has `main` alone, with `main` tracking nothing.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    let first = CommitSpec {
        message: "one".to_owned(),
        files: vec![("a.txt".to_owned(), b"a\n".to_vec())],
        ..CommitSpec::default()
    };
    git.bare_remote("origin", "main", &[first])
        .expect("a remote");
    let clone = tree.root().join("clone");
    git.clone_remote("origin", &clone).expect("a clone");
    git.run(&clone, &["branch", "--unset-upstream"])
        .expect("no upstream");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        clone,
    }
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        let output = git.run(&self.clone, args).expect("git output");
        output.trim_end().to_owned()
    }

    fn head(&self) -> Option<String> {
        head_branch(&self.programs, &Spans::default(), "api", &self.clone).expect("a head")
    }

    fn tracking(&self) -> Option<String> {
        tracking(&self.programs, &Spans::default(), "api", &self.clone).expect("a tracking")
    }

    fn set_upstream(&self, upstream: &str) -> Result<(), GitFailure> {
        set_upstream(
            &self.programs,
            &Spans::default(),
            "api",
            &self.clone,
            upstream,
        )
    }

    fn config(&self) -> String {
        self.git(&["config", "--local", "--list"])
    }
}

fn message(answer: Result<(), GitFailure>) -> RepoMessage {
    match answer {
        Err(GitFailure::Repo(error)) => error.message,
        other => panic!("no repo error: {other:?}"),
    }
}

#[test]
fn head_branch_is_the_branch_head_is_on_and_none_when_detached() {
    let f = fixture();
    assert_eq!(f.head().as_deref(), Some("main"));

    f.git(&["checkout", "--quiet", "--detach"]);

    assert_eq!(f.head(), None);
    assert_eq!(f.tracking(), None);
}

#[test]
fn a_tag_named_like_the_branch_changes_neither_its_name_nor_its_upstream() {
    let f = fixture();
    f.git(&["tag", "--no-sign", "main"]);

    f.set_upstream("origin/main").expect("an upstream");

    assert_eq!(f.head().as_deref(), Some("main"));
    assert_eq!(f.tracking().as_deref(), Some("origin/main"));
    assert_eq!(f.git(&["config", "branch.main.remote"]), "origin");
    assert_eq!(f.git(&["config", "branch.main.merge"]), "refs/heads/main");
}

#[test]
fn setting_is_the_value_of_a_key_and_none_when_it_is_unset() {
    let f = fixture();
    let spans = Spans::default();
    let read = |key| setting(&f.programs, &spans, "api", &f.clone, key).expect("an answer");
    assert_eq!(read("branch.main.remote"), None);

    f.git(&["config", "branch.main.remote", "origin"]);

    assert_eq!(read("branch.main.remote").as_deref(), Some("origin"));
}

#[test]
fn tracking_needs_both_the_remote_and_the_merge_ref() {
    let f = fixture();
    assert_eq!(f.tracking(), None);
    f.git(&["config", "branch.main.remote", "origin"]);
    assert_eq!(f.tracking(), None);
    f.git(&["config", "--unset", "branch.main.remote"]);
    f.git(&["config", "branch.main.merge", "refs/heads/main"]);
    assert_eq!(f.tracking(), None);

    f.git(&["config", "branch.main.remote", "origin"]);

    assert_eq!(f.tracking().as_deref(), Some("origin/main"));
}

#[test]
fn set_upstream_takes_a_branch_the_remote_does_not_have() {
    let f = fixture();
    f.git(&["checkout", "--quiet", "-b", "env.one"]);
    let spans = Spans::default();

    set_upstream(
        &f.programs,
        &spans,
        "api",
        &f.clone,
        "origin/feature/unpushed",
    )
    .expect("an upstream");

    assert_eq!(f.tracking().as_deref(), Some("origin/feature/unpushed"));
    assert_eq!(f.git(&["config", "branch.env.one.remote"]), "origin");
    assert_eq!(
        f.git(&["config", "branch.env.one.merge"]),
        "refs/heads/feature/unpushed"
    );
    let spans = spans.0.lock().expect("the spans");
    let names: Vec<&str> = spans.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["git symbolic-ref", "git config", "git config"]);
}

#[test]
fn set_upstream_refuses_an_empty_branch_and_writes_nothing() {
    let f = fixture();
    let before = f.config();

    for upstream in ["origin/", "origin"] {
        let expected = RepoMessage::BadUpstream {
            name: "api".to_owned(),
            upstream: upstream.to_owned(),
        };
        assert_eq!(message(f.set_upstream(upstream)), expected);
    }

    assert_eq!(f.config(), before);
}

#[test]
fn set_upstream_refuses_a_detached_head_and_writes_nothing() {
    let f = fixture();
    f.git(&["checkout", "--quiet", "--detach"]);
    let before = f.config();

    let answer = f.set_upstream("origin/main");

    let expected = RepoMessage::HeadDetached {
        name: "api".to_owned(),
        path: f.clone.clone(),
        upstream: "origin/main".to_owned(),
    };
    assert_eq!(message(answer), expected);
    assert_eq!(f.config(), before);
}

#[test]
fn a_write_git_refuses_is_an_upstream_write_failure() {
    let f = fixture();
    std::fs::write(f.clone.join(".git/config.lock"), "").expect("a held lock");

    let answer = f.set_upstream("origin/main");

    let expected = RepoMessage::GitFailure {
        operation: GitOperation::SetUpstream,
        repo: "api".to_owned(),
    };
    assert_eq!(message(answer), expected);
}

#[test]
fn outside_a_repository_head_branch_and_tracking_fail_and_setting_finds_no_key() {
    let f = fixture();
    let plain = f.tree.root().join("plain");
    std::fs::create_dir(&plain).expect("a directory");
    let spans = Spans::default();

    let head = head_branch(&f.programs, &spans, "api", &plain);
    let tracked = tracking(&f.programs, &spans, "api", &plain);
    let value = setting(&f.programs, &spans, "api", &plain, "branch.main.remote");

    assert_eq!(failed_operation(head), GitOperation::Tracking);
    assert_eq!(failed_operation(tracked), GitOperation::Tracking);
    assert_eq!(value.expect("an answer"), None);
}
