//! `ws disconnect`: the upstream removed from each selected worktree of a fixture workspace.

use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const CONFIG: &str = "\
env_aliases = [\"alpha\"]

[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"

[[project_repository]]
name = \"docs\"
pinned = true
";

/// A workspace of the projects of `CONFIG`, each with a worktree in `alpha` that follows a branch of
/// `origin`.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
        for project in ["api", "web", "docs"] {
            builder = builder.seeded_project(project, &["alpha"]);
        }
        let root = builder.build().expect("a workspace").root;
        let fixture = Self { tree, root };
        for project in ["api", "web", "docs"] {
            let worktree = format!("alpha/{project}");
            fixture.git(&worktree, &["config", "branch.alpha.remote", "origin"]);
            fixture.git(
                &worktree,
                &["config", "branch.alpha.merge", "refs/heads/feat/x"],
            );
        }
        fixture
    }

    fn disconnect(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "disconnect"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    fn git(&self, worktree: &str, args: &[&str]) {
        let git = Git::new(&self.tree).expect("git");
        git.run(&self.root.join(worktree), args)
            .expect("a git call");
    }

    /// The remote and merge ref of `branch` that `worktree` reads.
    fn upstream(&self, worktree: &str, branch: &str) -> [Option<String>; 2] {
        let git = Git::new(&self.tree).expect("git");
        let path = self.root.join(worktree);
        ["remote", "merge"].map(|name| {
            let key = format!("branch.{branch}.{name}");
            git.setting(&path, &key).expect("a setting")
        })
    }

    /// Holds the lock of the configuration every worktree of `project` writes.
    fn lock_config(&self, project: &str) {
        let lock = self
            .root
            .join("projects")
            .join(project)
            .join(".git/config.lock");
        std::fs::write(lock, "").expect("a held lock");
    }

    /// The bytes of the configuration every worktree of `project` writes.
    fn config(&self, project: &str) -> Vec<u8> {
        let path = self.root.join("projects").join(project).join(".git/config");
        std::fs::read(path).expect("a configuration")
    }
}

const NOTHING: [Option<String>; 2] = [None, None];

/// The upstream every branch `alpha` of the fixture starts with.
fn followed() -> [Option<String>; 2] {
    ["origin", "refs/heads/feat/x"].map(|value| Some(value.to_owned()))
}

fn at(repo: &str) -> Value {
    json!({"env": "alpha", "repo": repo})
}

fn document() -> Value {
    json!({
        "patterns": ["alpha"],
        "disconnected": [at("api"), at("web")],
        "count": 2,
        "failed": null,
        "unattempted": [],
        "skipped_pinned": [at("docs")],
        "missing": [],
    })
}

#[test]
fn each_upstream_is_removed_and_a_pinned_worktree_keeps_its_own() {
    let fixture = Fixture::new();

    assert_eq!(
        fixture
            .disconnect(&["alpha", "--json"])
            .document("ws disconnect"),
        document()
    );

    assert_eq!(fixture.upstream("alpha/api", "alpha"), NOTHING);
    assert_eq!(fixture.upstream("alpha/web", "alpha"), NOTHING);
    assert_eq!(fixture.upstream("alpha/docs", "alpha"), followed());
}

#[test]
fn a_worktree_without_an_upstream_is_listed_again_and_nothing_is_written() {
    let fixture = Fixture::new();
    let human = fixture.disconnect(&["alpha"]);
    assert!(matches!(human.termination, Termination::Success));
    assert_eq!(
        human.stdout,
        "✓ Disconnected 2 worktree(s)\n  alpha/api\n  alpha/web\n  skipped (pinned): alpha/docs\n"
    );
    assert_eq!(human.stderr, "");
    let before = [fixture.config("api"), fixture.config("web")];

    assert_eq!(
        fixture.disconnect(&["alpha", "--json"]).document("again"),
        document()
    );

    assert_eq!([fixture.config("api"), fixture.config("web")], before);
}

#[test]
fn a_detached_worktree_loses_the_upstream_of_the_branch_of_its_env() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["checkout", "--detach"]);

    fixture
        .disconnect(&["alpha/api", "--json"])
        .document("detached");

    assert_eq!(fixture.upstream("alpha/api", "alpha"), NOTHING);
}

#[test]
fn the_branch_checked_out_is_the_one_disconnected() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["checkout", "-q", "-b", "topic"]);
    fixture.git("alpha/api", &["config", "branch.topic.remote", "origin"]);
    fixture.git(
        "alpha/api",
        &["config", "branch.topic.merge", "refs/heads/feat/x"],
    );

    fixture
        .disconnect(&["alpha/api", "--json"])
        .document("a branch of its own");

    assert_eq!(fixture.upstream("alpha/api", "topic"), NOTHING);
    assert_eq!(fixture.upstream("alpha/api", "alpha"), followed());
}

#[track_caller]
fn reported(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
    assert_eq!(ended.termination.exit_code(), 1);
}

#[test]
fn a_removal_that_fails_stops_the_run_and_the_text_names_what_was_not_attempted() {
    let fixture = Fixture::new();
    fixture.lock_config("api");

    let ended = fixture.disconnect(&["alpha"]);

    reported(&ended);
    assert_eq!(ended.stdout, "  skipped (pinned): alpha/docs\n");
    assert!(
        ended.stderr.starts_with("alpha/api: ") && ended.stderr.contains("--unset-upstream"),
        "{}",
        ended.stderr
    );
    assert!(
        ended.stderr.ends_with("\nnot attempted: alpha/web\n"),
        "{}",
        ended.stderr
    );
    assert_eq!(fixture.upstream("alpha/web", "alpha"), followed());
}

#[test]
fn the_document_of_a_stopped_run_carries_the_failure_and_stderr_stays_empty() {
    let fixture = Fixture::new();
    fixture.lock_config("api");

    let ended = fixture.disconnect(&["alpha", "--json"]);

    reported(&ended);
    assert_eq!(ended.stderr, "");
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_eq!(document["disconnected"], json!([]));
    assert_eq!(document["count"], 0);
    assert_eq!(document["failed"]["env"], "alpha");
    assert_eq!(document["failed"]["repo"], "api");
    let error = document["failed"]["error"].as_str().expect("an error");
    assert!(error.contains("--unset-upstream"), "{error}");
    assert_eq!(document["unattempted"], json!([at("web")]));
}

#[test]
fn a_failure_of_the_last_worktree_has_no_row_of_what_was_not_attempted() {
    let fixture = Fixture::new();
    fixture.lock_config("web");

    let ended = fixture.disconnect(&["alpha"]);

    reported(&ended);
    assert!(ended.stderr.starts_with("alpha/web: "), "{}", ended.stderr);
    assert!(!ended.stderr.contains("not attempted"), "{}", ended.stderr);
}

#[test]
fn a_branch_with_a_remote_and_no_merge_ref_is_refused_by_git() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["config", "--unset", "branch.alpha.merge"]);

    let ended = fixture.disconnect(&["alpha/api"]);

    reported(&ended);
    assert!(
        ended.stderr.contains("--unset-upstream"),
        "{}",
        ended.stderr
    );
    assert_eq!(
        fixture.upstream("alpha/api", "alpha"),
        [Some("origin".to_owned()), None]
    );
}
