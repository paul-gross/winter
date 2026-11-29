//! The read and the write of `push.default`, run against the host's git in fixture repositories.

use std::path::{Path, PathBuf};

use winter_workspace_core::{
    GitFailure, GitOperation, OsPrograms, ProcessEnv, RepoMessage, push_default,
    set_push_default_upstream,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

/// A project's source checkout, under a global configuration that sets no `push.default`.
struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    source: PathBuf,
}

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
    let source = tree.root().join("source");
    git.clone_remote("origin", &source).expect("a clone");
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
        source,
    }
}

impl Fixture {
    fn git(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn run(&self, path: &Path, args: &[&str]) -> String {
        self.git().run(path, args).expect("git output")
    }

    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.tree.root().join(name);
        self.git()
            .add_worktree(&self.source, &path, name, "main")
            .expect("a worktree");
        path
    }

    fn read(&self, path: &Path) -> Option<String> {
        push_default(&self.programs, &Spans::default(), "api", path).expect("an answer")
    }

    fn write(&self, path: &Path) {
        set_push_default_upstream(&self.programs, &Spans::default(), "api", path).expect("a write");
    }

    /// What the configuration the project's checkouts share holds for `push.default`.
    fn shared_value(&self) -> String {
        let config = self.source.join(".git/config");
        let config = config.to_str().expect("a path");
        self.run(&self.source, &["config", "--file", config, "push.default"])
    }
}

fn assert_config_failure<T: std::fmt::Debug>(answer: Result<T, GitFailure>, cause: &str) {
    let Err(GitFailure::Repo(error)) = answer else {
        panic!("{answer:?}");
    };
    assert!(
        matches!(
            &error.message,
            RepoMessage::GitFailure { operation: GitOperation::Config, repo } if repo == "api"
        ),
        "{:?}",
        error.message
    );
    let stderr = error.stderr.expect("what git said");
    assert!(stderr.contains(cause), "{stderr}");
}

#[test]
fn push_default_is_none_when_nothing_sets_it() {
    let f = fixture();

    assert_eq!(f.read(&f.source), None);
}

#[test]
fn push_default_answers_the_value_only_the_global_configuration_sets() {
    let f = fixture();
    f.run(
        &f.source,
        &["config", "--global", "push.default", "matching"],
    );

    assert_eq!(f.read(&f.source).as_deref(), Some("matching"));
}

#[test]
fn a_write_in_a_worktree_is_read_by_every_checkout_of_the_project() {
    let f = fixture();
    let first = f.worktree("first");
    let second = f.worktree("second");
    f.run(&f.source, &["config", "--global", "push.default", "simple"]);

    f.write(&first);

    assert_eq!(f.shared_value(), "upstream\n");
    for path in [&f.source, &first, &second] {
        assert_eq!(f.read(path).as_deref(), Some("upstream"), "{path:?}");
    }
}

#[test]
fn a_write_with_worktree_configuration_on_leaves_the_worktree_file_unchanged() {
    let f = fixture();
    let worktree = f.worktree("first");
    f.run(&f.source, &["config", "extensions.worktreeConfig", "true"]);
    f.run(&worktree, &["config", "--worktree", "user.name", "A"]);
    let own = f.source.join(".git/worktrees/first/config.worktree");
    let before = std::fs::read(&own).expect("the worktree configuration");

    f.write(&worktree);

    assert_eq!(f.shared_value(), "upstream\n");
    assert_eq!(
        std::fs::read(&own).expect("the worktree configuration"),
        before
    );
}

#[test]
fn a_write_under_a_held_configuration_lock_is_a_config_failure_with_gits_cause() {
    let f = fixture();
    let worktree = f.worktree("first");
    std::fs::write(f.source.join(".git/config.lock"), "").expect("a lock");

    let answer = set_push_default_upstream(&f.programs, &Spans::default(), "api", &worktree);

    assert_config_failure(answer, "could not lock config file");
}

#[test]
fn a_read_of_a_broken_configuration_is_a_config_failure() {
    let f = fixture();
    std::fs::write(f.source.join(".git/config"), "[broken\n").expect("a config");

    let answer = push_default(&f.programs, &Spans::default(), "api", &f.source);

    assert_config_failure(answer, "bad config");
}

#[test]
fn the_read_and_the_write_are_each_one_git_config_span() {
    let f = fixture();
    let spans = Spans::default();

    push_default(&f.programs, &spans, "api", &f.source).expect("an answer");
    set_push_default_upstream(&f.programs, &spans, "api", &f.source).expect("a write");

    let span = (
        "git config".to_owned(),
        vec![("winter.repo".to_owned(), "api".to_owned())],
    );
    assert_eq!(*spans.0.lock().expect("the spans"), [span.clone(), span]);
}
