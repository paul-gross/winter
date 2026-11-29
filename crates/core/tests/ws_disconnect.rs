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

    /// The remote and merge ref of the branch `alpha` that `worktree` reads.
    fn upstream(&self, worktree: &str) -> [String; 2] {
        let git = Git::new(&self.tree).expect("git");
        let path = self.root.join(worktree);
        ["branch.alpha.remote", "branch.alpha.merge"]
            .map(|key| git.setting(&path, key).expect("a setting"))
    }

    /// The bytes of the configuration every worktree of `project` writes.
    fn config(&self, project: &str) -> Vec<u8> {
        let path = self.root.join("projects").join(project).join(".git/config");
        std::fs::read(path).expect("a configuration")
    }
}

const NOTHING: [&str; 2] = ["", ""];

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

    assert_eq!(fixture.upstream("alpha/api"), NOTHING);
    assert_eq!(fixture.upstream("alpha/web"), NOTHING);
    assert_eq!(
        fixture.upstream("alpha/docs"),
        ["origin", "refs/heads/feat/x"]
    );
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

    assert_eq!(fixture.upstream("alpha/api"), NOTHING);
}

#[test]
fn a_removal_that_fails_stops_the_run_and_the_text_names_what_was_not_attempted() {
    let fixture = Fixture::new();
    std::fs::write(fixture.root.join("projects/api/.git/config.lock"), "").expect("a held lock");

    let ended = fixture.disconnect(&["alpha"]);

    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}",
        ended.termination
    );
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
    assert_eq!(
        fixture.upstream("alpha/web"),
        ["origin", "refs/heads/feat/x"]
    );
}
