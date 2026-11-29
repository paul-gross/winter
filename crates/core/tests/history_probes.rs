//! The work-preservation probes of the history commands, run against the host's git in fixture repositories.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use winter_workspace_core::{
    Branch, CommandTracer, GitFailure, GitOperation, OsFiles, OsPrograms, PinPorts, RunPrograms,
    Selected, active_branch, commit, has_ref, safety_ref, unpushed,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree};

#[path = "support/spans.rs"]
#[allow(dead_code)]
mod spans;
use spans::Spans;

#[path = "support/failures.rs"]
mod failures;
use failures::failed_operation;
#[path = "support/failed_spans.rs"]
mod failed_spans;
use failed_spans::Failures;
#[path = "support/programs.rs"]
mod programs;

/// A clone of a remote that has `main` alone, on `main`, which tracks `origin/main`.
struct Fixture {
    tree: TempTree,
    programs: OsPrograms,
    clone: PathBuf,
}

fn spec(message: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(format!("{message}.txt"), b"x\n".to_vec())],
        ..CommitSpec::default()
    }
}

fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let git = Git::new(&tree).expect("git");
    git.bare_remote("origin", "main", &[spec("one")])
        .expect("a remote");
    let clone = tree.root().join("clone");
    git.clone_remote("origin", &clone).expect("a clone");
    let programs = programs::pinned(&tree);
    Fixture {
        tree,
        programs,
        clone,
    }
}

fn selected(path: PathBuf) -> Selected {
    Selected {
        env: "alpha".to_owned(),
        repo: "api".to_owned(),
        path,
        main_branch: "main".to_owned(),
        pinned: false,
        nested: false,
    }
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        let output = git.run(&self.clone, args).expect("git output");
        output.trim_end().to_owned()
    }

    fn commit_on_head(&self, message: &str) -> String {
        let git = Git::new(&self.tree).expect("git");
        git.commit(&self.clone, &spec(message)).expect("a commit")
    }

    /// Makes `branch` track `merge` of `origin`, whether or not either exists.
    fn configure_upstream(&self, branch: &str, merge: &str) {
        self.git(&["config", &format!("branch.{branch}.remote"), "origin"]);
        let value = format!("refs/heads/{merge}");
        self.git(&["config", &format!("branch.{branch}.merge"), &value]);
    }

    /// Makes the remote-tracking ref `origin/<name>` name the commit of `HEAD`.
    fn fetched(&self, name: &str) {
        let reference = format!("refs/remotes/origin/{name}");
        self.git(&["update-ref", &reference, "HEAD"]);
    }

    /// Calls `probe` with the ports and the worktree of the clone, and answers it with the spans it opened.
    fn probe<T>(&self, probe: impl FnOnce(&PinPorts<'_>, &Selected) -> T) -> (T, Vec<String>) {
        let spans = Spans::default();
        let answer = probe(
            &ports(&self.programs, &spans),
            &selected(self.clone.clone()),
        );
        let names = spans.0.into_inner().expect("the spans");
        (answer, names.into_iter().map(|(name, _)| name).collect())
    }

    fn safety(&self, branch: Branch<'_>) -> String {
        self.probe(|ports, wt| safety_ref(ports, wt, branch))
            .0
            .expect("a safety ref")
    }

    fn branch(&self) -> Option<String> {
        self.probe(active_branch).0.expect("a branch read")
    }

    fn id(&self, rev: &str) -> Option<String> {
        self.probe(|ports, wt| commit(ports, wt, rev))
            .0
            .expect("a commit read")
    }

    fn resolves(&self, rev: &str) -> bool {
        self.probe(|ports, wt| has_ref(ports, wt, rev))
            .0
            .expect("an answer")
    }
}

fn ports<'p>(programs: &'p dyn RunPrograms, tracer: &'p dyn CommandTracer) -> PinPorts<'p> {
    PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs,
        tracer,
    }
}

#[test]
fn safety_ref_of_head_is_the_configured_upstream_when_its_ref_is_fetched() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha"]);
    f.configure_upstream("alpha", "feature/one");
    f.fetched("feature/one");

    let (answer, spans) = f.probe(|ports, wt| safety_ref(ports, wt, Branch::Head));

    assert_eq!(answer.expect("a safety ref"), "origin/feature/one");
    assert_eq!(
        spans,
        [
            "git symbolic-ref",
            "git config",
            "git config",
            "git rev-parse"
        ]
    );
}

#[test]
fn safety_ref_of_a_branch_with_no_upstream_is_the_main_branch_of_origin() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha", "--no-track"]);

    assert_eq!(f.safety(Branch::Head), "origin/main");
    assert_eq!(f.safety(Branch::Named("alpha")), "origin/main");
}

#[test]
fn safety_ref_is_the_main_branch_of_origin_when_only_one_of_remote_and_merge_is_set() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha", "--no-track"]);
    f.git(&["config", "branch.alpha.remote", "origin"]);

    assert_eq!(f.safety(Branch::Head), "origin/main");
}

#[test]
fn safety_ref_of_an_upstream_that_is_not_fetched_is_the_main_branch_of_origin() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha"]);
    f.configure_upstream("alpha", "feature");

    assert_eq!(f.safety(Branch::Head), "origin/main");
}

#[test]
fn safety_ref_of_a_detached_head_is_the_main_branch_of_origin() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha"]);
    f.configure_upstream("alpha", "feature");
    f.fetched("feature");
    f.git(&["switch", "--detach"]);

    assert_eq!(f.safety(Branch::Head), "origin/main");
}

#[test]
fn safety_ref_of_a_named_branch_is_its_own_upstream_while_head_is_on_another() {
    let f = fixture();
    f.git(&["branch", "--no-track", "alpha"]);
    f.configure_upstream("alpha", "feature");
    f.fetched("feature");

    assert_eq!(f.branch().as_deref(), Some("main"));
    assert_eq!(f.safety(Branch::Named("alpha")), "origin/feature");
    assert_eq!(f.safety(Branch::Head), "origin/main");
}

#[test]
fn unpushed_counts_the_commits_on_the_moving_ref_and_not_on_the_safety_ref() {
    let f = fixture();
    f.git(&["switch", "-c", "other"]);
    f.commit_on_head("theirs");
    f.fetched("feature");
    f.git(&["switch", "-c", "alpha", "main"]);
    f.commit_on_head("two");
    f.commit_on_head("three");

    let count = |from, safety| {
        let (answer, spans) = f.probe(|ports, wt| unpushed(ports, wt, from, safety));
        assert_eq!(spans, ["git rev-list"]);
        answer.expect("a count")
    };

    assert_eq!(count("alpha", "origin/feature"), 2);
    assert_eq!(count("HEAD", "origin/main"), 2);
    assert_eq!(count("main", "origin/main"), 0);
}

#[test]
fn unpushed_counts_a_ref_that_has_the_name_of_a_path_in_the_worktree() {
    let f = fixture();
    f.git(&["switch", "-c", "alpha"]);
    f.commit_on_head("two");
    std::fs::create_dir(f.clone.join("alpha")).expect("a directory");
    std::fs::write(f.clone.join("HEAD"), "x\n").expect("a written file");

    for from in ["alpha", "HEAD"] {
        let (answer, _) = f.probe(|ports, wt| unpushed(ports, wt, from, "origin/main"));

        assert_eq!(answer.expect("a count"), 1, "{from}");
    }
}

#[test]
fn unpushed_of_a_count_that_is_no_number_answers_internal() {
    let f = fixture();
    let stub = f.tree.root().join("bin/git");
    std::fs::write(&stub, "#!/bin/sh\necho many\n").expect("a stand-in git");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("a mode");

    let (answer, _) = f.probe(|ports, wt| unpushed(ports, wt, "HEAD", "origin/main"));

    assert!(matches!(answer, Err(GitFailure::Internal(_))), "{answer:?}");
}

#[test]
fn unpushed_without_the_main_branch_of_origin_is_a_failed_abandonment_probe() {
    let f = fixture();
    f.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    let failures = Failures::default();

    let answer = unpushed(
        &ports(&f.programs, &failures),
        &selected(f.clone.clone()),
        "HEAD",
        "origin/main",
    );

    assert_eq!(failed_operation(answer), GitOperation::AbandonmentProbe);
    assert_eq!(
        failures.0.into_inner().expect("the failures"),
        [("git rev-list".to_owned(), "RepoError".to_owned())]
    );
}

#[test]
fn active_branch_and_commit_of_a_branch_with_commits() {
    let f = fixture();
    f.git(&["switch", "-c", "feature/one"]);
    let sha = f.commit_on_head("two");
    f.git(&["tag", "-a", "-m", "annotated", "marked"]);
    // A tag of the name of the branch does not change the name that is answered.
    f.git(&["tag", "feature/one"]);

    assert_eq!(f.branch().as_deref(), Some("feature/one"));
    assert_eq!(f.id("HEAD"), Some(sha.clone()));
    assert_eq!(f.id("marked"), Some(sha.clone()));
    assert_eq!(f.id("refs/heads/feature/one"), Some(sha));
    assert_eq!(f.id("refs/heads/absent"), None);
}

#[test]
fn active_branch_of_a_detached_head_is_none() {
    let f = fixture();
    let sha = f.git(&["rev-parse", "HEAD"]);
    f.git(&["switch", "--detach"]);

    assert_eq!(f.branch(), None);
    assert_eq!(f.id("HEAD"), Some(sha));
}

#[test]
fn an_unborn_head_names_its_branch_and_no_commit() {
    let f = fixture();
    f.git(&["switch", "--orphan", "fresh"]);

    assert_eq!(f.branch().as_deref(), Some("fresh"));
    assert_eq!(f.id("HEAD"), None);
    assert_eq!(f.safety(Branch::Head), "origin/main");
}

#[test]
fn has_ref_is_true_for_a_tag_a_remote_tracking_ref_and_a_commit_id_and_false_for_an_absent_ref() {
    let f = fixture();
    let sha = f.git(&["rev-parse", "HEAD"]);
    f.git(&["tag", "v1"]);

    assert!(f.resolves("v1"));
    assert!(f.resolves("origin/main"));
    assert!(f.resolves(&sha));
    assert!(!f.resolves("origin/absent"));
}

#[test]
fn a_configuration_git_cannot_read_is_a_failed_tracking_read() {
    let f = fixture();
    std::fs::write(f.clone.join(".git/config"), "[broken\n").expect("a written file");

    let head = f.probe(active_branch).0;
    let safety = |branch| f.probe(|ports, wt| safety_ref(ports, wt, branch)).0;

    assert_eq!(failed_operation(head), GitOperation::TrackingRead);
    for branch in [Branch::Head, Branch::Named("main")] {
        assert_eq!(failed_operation(safety(branch)), GitOperation::TrackingRead);
    }
}

#[test]
fn the_probes_of_a_path_that_is_not_there_answer_internal() {
    let f = fixture();
    let wt = selected(f.tree.root().join("absent"));
    let spans = Spans::default();
    let ports = ports(&f.programs, &spans);
    fn internal<T: std::fmt::Debug>(answer: Result<T, GitFailure>) {
        assert!(matches!(answer, Err(GitFailure::Internal(_))), "{answer:?}");
    }

    internal(has_ref(&ports, &wt, "HEAD"));
    internal(safety_ref(&ports, &wt, Branch::Head));
    internal(safety_ref(&ports, &wt, Branch::Named("main")));
    internal(unpushed(&ports, &wt, "HEAD", "origin/main"));
    internal(active_branch(&ports, &wt));
    internal(commit(&ports, &wt, "HEAD"));
}
