//! The git reads of a restack, run against the host's git in fixture repositories.

use std::path::{Path, PathBuf};

use winter_workspace_core::{
    GitFailure, GitOperation, NoTrace, OsFiles, OsPrograms, PinPorts, ProcessEnv, RepoMessage,
    ancestor, branch, fork, rebasing, tip,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    clone: PathBuf,
    first: String,
}

fn commit(message: &str, file: &str, content: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), content.as_bytes().to_vec())],
        ..CommitSpec::default()
    }
}

/// A clone on `main`, whose one commit is `first`.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    git.bare_remote("origin", "main", &[commit("one", "a.txt", "a\n")])
        .expect("a remote");
    let clone = tree.root().join("clone");
    git.clone_remote("origin", &clone).expect("a clone");
    let first = git
        .run(&clone, &["rev-parse", "HEAD"])
        .expect("a head")
        .trim()
        .to_owned();
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        ),
        false,
    );
    Fixture {
        tree,
        programs,
        clone,
        first,
    }
}

impl Fixture {
    fn ports(&self) -> PinPorts<'_> {
        PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &self.programs,
            tracer: &NoTrace,
        }
    }

    fn git(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn out(&self, args: &[&str]) -> String {
        let out = self.git().run(&self.clone, args).expect("git output");
        out.trim().to_owned()
    }

    /// Commits `content` to `file` on the branch the clone is on, and answers the commit.
    fn commit(&self, file: &str, content: &str) -> String {
        self.git()
            .commit(&self.clone, &commit(content, file, content))
            .expect("a commit");
        self.out(&["rev-parse", "HEAD"])
    }

    /// The branch `pred` one commit above `main`, and `env` one commit above `pred`. Answers the tip of `pred`.
    fn stack(&self) -> String {
        self.out(&["switch", "-c", "pred"]);
        let pred = self.commit("pred.txt", "pred\n");
        self.out(&["switch", "-c", "env"]);
        self.commit("env.txt", "env\n");
        pred
    }

    fn amend_pred(&self) {
        self.out(&["switch", "pred"]);
        self.out(&["commit", "--amend", "-m", "amended"]);
    }

    /// A directory that is no repository and that no repository holds.
    fn plain(&self) -> PathBuf {
        let plain = self.tree.root().join("plain");
        std::fs::create_dir(&plain).expect("a directory");
        plain
    }

    /// A directory that is no repository, inside the clone, which git would answer for.
    fn nested_plain(&self) -> PathBuf {
        let nested = self.clone.join("nested");
        std::fs::create_dir(&nested).expect("a directory");
        nested
    }

    /// A repository by its `.git` file, which names a git directory that is not there.
    fn broken(&self) -> PathBuf {
        let broken = self.plain();
        let gitdir = format!("gitdir: {}\n", self.missing().display());
        std::fs::write(broken.join(".git"), gitdir).expect("a .git file");
        broken
    }

    fn missing(&self) -> PathBuf {
        self.tree.root().join("missing")
    }

    /// Every worktree that is missing or is no repository.
    fn no_repositories(&self) -> [PathBuf; 3] {
        [self.missing(), self.plain(), self.nested_plain()]
    }

    fn tip(&self, path: &Path, name: &str) -> Option<String> {
        tip(&self.ports(), "api", path, name).expect("a tip")
    }

    fn ancestor(&self, path: &Path, a: &str, b: &str) -> bool {
        ancestor(&self.ports(), "api", path, a, b).expect("an answer")
    }

    fn fork(&self, path: &Path) -> Option<String> {
        fork(
            &self.ports(),
            "api",
            path,
            "refs/heads/pred",
            "refs/heads/env",
        )
        .expect("a fork point")
    }

    fn rebasing(&self, path: &Path) -> bool {
        rebasing(&self.ports(), "api", path).expect("an answer")
    }
}

#[test]
fn tip_of_a_full_branch_name_is_the_branch_and_not_a_tag_of_the_same_name() {
    let f = fixture();
    f.out(&["switch", "-c", "x"]);
    let on_branch = f.commit("x.txt", "x\n");
    f.out(&["tag", "x", &f.first]);

    assert_eq!(f.tip(&f.clone, "refs/heads/x"), Some(on_branch));
    assert_eq!(f.tip(&f.clone, "refs/tags/x"), Some(f.first.clone()));
}

#[test]
fn tip_is_none_for_a_missing_branch_a_missing_worktree_and_a_directory_that_is_no_repository() {
    let f = fixture();

    assert_eq!(f.tip(&f.clone, "refs/heads/absent"), None);
    for path in f.no_repositories() {
        assert_eq!(f.tip(&path, "refs/heads/main"), None, "{path:?}");
    }
}

#[test]
fn ancestor_is_true_for_an_ancestor_alone() {
    let f = fixture();
    f.stack();

    assert!(f.ancestor(&f.clone, "refs/heads/pred", "refs/heads/env"));
    assert!(f.ancestor(&f.clone, "refs/heads/env", "refs/heads/env"));
    assert!(!f.ancestor(&f.clone, "refs/heads/env", "refs/heads/pred"));
    assert!(!f.ancestor(&f.clone, "refs/heads/absent", "refs/heads/env"));
    for path in f.no_repositories() {
        assert!(
            !f.ancestor(&path, "refs/heads/main", "refs/heads/main"),
            "{path:?}"
        );
    }
}

#[test]
fn fork_after_the_predecessor_is_amended_is_its_old_tip_and_not_the_merge_base() {
    let f = fixture();
    let old = f.stack();
    f.amend_pred();
    assert_eq!(f.out(&["merge-base", "pred", "env"]), f.first);

    assert_eq!(f.fork(&f.clone), Some(old));
    for path in f.no_repositories() {
        assert_eq!(f.fork(&path), None, "{path:?}");
    }
}

#[test]
fn fork_is_none_when_the_reflog_that_held_the_old_tip_is_expired() {
    let f = fixture();
    f.stack();
    f.amend_pred();
    f.out(&["reflog", "expire", "--expire=all", "refs/heads/pred"]);

    assert_eq!(f.fork(&f.clone), None);
}

/// Stops a rebase, run with `backend`, on a conflict in a linked worktree and in the clone itself.
fn stopped_on_a_conflict(backend: &str, marker: &str) {
    let f = fixture();
    f.out(&["switch", "-c", "topic"]);
    f.commit("a.txt", "topic\n");
    f.out(&["switch", "main"]);
    f.commit("a.txt", "main\n");
    let linked = f.tree.root().join("linked");
    let at = linked.to_str().expect("UTF-8");
    f.out(&["worktree", "add", at, "topic"]);
    assert!(!f.rebasing(&linked));
    assert!(!f.rebasing(&f.clone));

    let rebase = ["rebase", backend, "main"];
    f.git().run(&linked, &rebase).expect_err("a conflict");

    assert!(f.rebasing(&linked));
    assert!(!f.rebasing(&f.clone), "the marker is the worktree's own");
    let located = f.git().run(&linked, &["rev-parse", "--git-path", marker]);
    let located = linked.join(located.expect("a path").trim());
    assert!(located.is_dir(), "the backend in use: {located:?}");

    f.git().run(&linked, &["rebase", "--abort"]).expect("abort");
    assert!(!f.rebasing(&linked));

    f.git()
        .run(&linked, &["switch", "--detach"])
        .expect("a detached worktree");
    f.out(&["switch", "topic"]);
    f.git().run(&f.clone, &rebase).expect_err("a conflict");

    assert!(f.rebasing(&f.clone));
}

#[test]
fn rebasing_is_true_while_a_merge_backend_rebase_is_stopped() {
    stopped_on_a_conflict("--merge", "rebase-merge");
}

#[test]
fn rebasing_is_true_while_an_apply_backend_rebase_is_stopped() {
    stopped_on_a_conflict("--apply", "rebase-apply");
}

#[test]
fn rebasing_is_false_in_a_missing_worktree_and_a_directory_that_is_no_repository() {
    let f = fixture();
    f.out(&["switch", "-c", "topic"]);
    f.commit("a.txt", "topic\n");
    f.out(&["switch", "main"]);
    f.commit("a.txt", "main\n");
    f.git()
        .run(&f.clone, &["rebase", "main", "topic"])
        .expect_err("a conflict");

    for path in f.no_repositories() {
        assert!(!f.rebasing(&path), "{path:?}");
    }
}

#[test]
fn rebasing_counts_a_marker_git_cannot_locate_as_absent() {
    let f = fixture();
    let broken = f.broken();
    f.git()
        .run(&broken, &["rev-parse", "--git-path", "rebase-merge"])
        .expect_err("git cannot locate the marker");

    assert!(!f.rebasing(&broken));
}

#[test]
fn branch_is_the_name_on_a_branch_and_none_when_head_is_detached() {
    let f = fixture();
    f.out(&["switch", "-c", "feature/x"]);
    f.out(&["tag", "feature/x"]);
    let on = branch(&f.ports(), "api", &f.clone).expect("a branch");
    f.out(&["switch", "--detach"]);
    let detached = branch(&f.ports(), "api", &f.clone).expect("a branch");

    assert_eq!(on.as_deref(), Some("feature/x"));
    assert_eq!(detached, None);
}

fn tracking_read_of_api() -> RepoMessage {
    RepoMessage::GitFailure {
        operation: GitOperation::TrackingRead,
        repo: "api".to_owned(),
    }
}

#[test]
fn branch_in_a_missing_worktree_or_a_directory_that_is_no_repository_is_a_tracking_read_error() {
    let f = fixture();

    for path in f.no_repositories() {
        let answer = branch(&f.ports(), "api", &path);

        let Err(GitFailure::Repo(error)) = answer else {
            panic!("{path:?}: {answer:?}");
        };
        assert_eq!(error.message, tracking_read_of_api(), "{path:?}");
        assert_eq!(error.cwd, Some(path), "no call of git to describe");
        assert_eq!(error.program, None);
    }
}

#[test]
fn branch_git_cannot_answer_for_is_the_tracking_read_error_of_the_call() {
    let f = fixture();
    let broken = f.broken();

    let answer = branch(&f.ports(), "api", &broken);

    let Err(GitFailure::Repo(error)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(error.message, tracking_read_of_api());
    assert_eq!(error.subcommand.as_deref(), Some("symbolic-ref"));
    assert_eq!(error.exit, Some(128));
}
