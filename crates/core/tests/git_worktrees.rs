//! The branch and worktree git operations over the program port, run against the host's git in fixture
//! repositories.

use std::path::{Path, PathBuf};

use winter_workspace_core::{
    GitFailure, GitOperation, OsFiles, OsPrograms, ProcessEnv, RepoMessage, branch_exists,
    common_dir, worktree_add, worktree_add_new, worktree_list,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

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
    let env = tree.env();
    let variables = env.variables();
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(variables.map(|(name, value)| (name.to_owned(), value.to_owned()))),
        false,
    );
    Fixture {
        tree,
        programs,
        source,
    }
}

impl Fixture {
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        let output = git.run(cwd, args).expect("git output");
        output.trim_end().to_owned()
    }

    fn at(&self, name: &str) -> PathBuf {
        self.tree.root().join(name)
    }
}

fn failed_operation<T: std::fmt::Debug>(answer: Result<T, GitFailure>) -> GitOperation {
    match answer {
        Err(GitFailure::Repo(error)) => match error.message {
            RepoMessage::GitFailure { operation, .. } => operation,
            other => panic!("another message: {other:?}"),
        },
        other => panic!("no repo error: {other:?}"),
    }
}

fn names(spans: &Spans) -> Vec<String> {
    let spans = spans.0.lock().expect("the spans");
    spans.iter().map(|(name, _)| name.clone()).collect()
}

#[test]
fn branch_exists_answers_by_the_exit_code_and_fails_on_any_other() {
    let f = fixture();
    let spans = Spans::default();
    let exists = |path: &Path, branch| branch_exists(&f.programs, &spans, "api", path, branch);

    assert!(exists(&f.source, "main").expect("an answer"));
    assert!(!exists(&f.source, "alpha").expect("an answer"));
    std::fs::create_dir(f.at("plain")).expect("a directory");
    let failed = failed_operation(exists(&f.at("plain"), "main"));

    assert_eq!(failed, GitOperation::BranchExists);
    assert_eq!(names(&spans), ["git show-ref"; 3]);
}

#[test]
fn worktree_add_new_branches_from_the_local_main_branch_with_no_upstream() {
    let f = fixture();
    // Without `--no-track`, this setting would give the branch an upstream.
    f.git(&f.source, &["config", "branch.autoSetupMerge", "always"]);
    f.git(
        &f.source,
        &["commit", "--quiet", "--allow-empty", "-m", "local"],
    );
    let location = f.at("alpha");
    let spans = Spans::default();

    worktree_add_new(
        &f.programs,
        &spans,
        "api",
        &f.source,
        &location,
        "alpha",
        "main",
    )
    .expect("a worktree");

    assert_eq!(f.git(&location, &["branch", "--show-current"]), "alpha");
    assert_eq!(
        f.git(&location, &["rev-parse", "HEAD"]),
        f.git(&f.source, &["rev-parse", "main"])
    );
    let config = f.git(&f.source, &["config", "--local", "--list"]);
    assert!(!config.contains("branch.alpha."), "{config}");
    assert_eq!(names(&spans), ["git worktree add"]);
}

#[test]
fn worktree_add_checks_out_an_existing_local_branch() {
    let f = fixture();
    f.git(&f.source, &["branch", "alpha"]);
    let location = f.at("alpha");
    let spans = Spans::default();

    worktree_add(&f.programs, &spans, "api", &f.source, &location, "alpha").expect("a worktree");

    assert_eq!(f.git(&location, &["branch", "--show-current"]), "alpha");
    assert_eq!(names(&spans), ["git worktree add"]);
}

#[test]
fn an_addition_git_refuses_is_a_worktree_add_failure() {
    let f = fixture();
    let spans = Spans::default();
    let location = f.at("alpha");

    let missing = worktree_add(&f.programs, &spans, "api", &f.source, &location, "nowhere");
    let taken = worktree_add_new(
        &f.programs,
        &spans,
        "api",
        &f.source,
        &location,
        "main",
        "main",
    );

    assert_eq!(failed_operation(missing), GitOperation::WorktreeAdd);
    assert_eq!(failed_operation(taken), GitOperation::WorktreeAdd);
}

#[test]
fn worktree_list_answers_every_worktree_path_one_holding_a_space_included() {
    let f = fixture();
    let spaced = f.at("an env");
    let detached = f.at("beta");
    f.git(&f.source, &["branch", "alpha"]);
    let spans = Spans::default();
    worktree_add(&f.programs, &spans, "api", &f.source, &spaced, "alpha").expect("a worktree");
    let args = ["worktree", "add", "--quiet", "--detach"];
    let beta = detached.to_str().expect("a path");
    f.git(&f.source, &[&args[..], &[beta]].concat());
    let spans = Spans::default();

    let mut listed = worktree_list(&f.programs, &spans, "api", &f.source).expect("a list");

    listed.sort();
    assert_eq!(listed, [spaced, detached, f.source.clone()]);
    assert_eq!(names(&spans), ["git worktree list"]);
}

#[test]
fn common_dir_is_the_same_resolved_path_for_a_source_checkout_and_its_worktree() {
    let f = fixture();
    let location = f.at("alpha");
    f.git(&f.source, &["branch", "alpha"]);
    let spans = Spans::default();
    worktree_add(&f.programs, &spans, "api", &f.source, &location, "alpha").expect("a worktree");
    std::os::unix::fs::symlink(&location, f.at("link")).expect("a link");
    let spans = Spans::default();
    let common = |path: &Path| common_dir(&OsFiles, &f.programs, &spans, "api", path);

    let expected = f.source.join(".git");
    for path in [&f.source, &location, &f.at("link")] {
        assert_eq!(common(path).expect("a directory"), expected, "{path:?}");
    }
    assert_eq!(names(&spans), ["git rev-parse"; 3]);
}

#[test]
fn a_directory_that_is_no_repository_fails_the_list_and_the_common_directory() {
    let f = fixture();
    std::fs::create_dir(f.at("plain")).expect("a directory");
    let spans = Spans::default();

    let listed = worktree_list(&f.programs, &spans, "api", &f.at("plain"));
    let common = common_dir(&OsFiles, &f.programs, &spans, "api", &f.at("plain"));

    assert_eq!(failed_operation(listed), GitOperation::WorktreeList);
    assert_eq!(failed_operation(common), GitOperation::CommonDir);
}
