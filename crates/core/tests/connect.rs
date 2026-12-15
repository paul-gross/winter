//! `connect`: the upstream each selected worktree of a fixture workspace is given, and what is reported of
//! the ones it is not.

use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, SelectionError, Termination};
use winter_workspace_test_support::{Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const CONFIG: &str = "\
env_aliases = [\"alpha\", \"beta\"]

[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"

[[project_repository]]
name = \"lib\"

[[project_repository]]
name = \"docs\"
pinned = true
";

/// A workspace of the projects of `CONFIG`, each with a worktree in `alpha` that follows nothing.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
        for project in ["api", "web", "lib", "docs"] {
            builder = builder.seeded_project(project, &["alpha"]);
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    fn connect(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["connect"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    fn git(&self, worktree: &str, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        git.run(&self.root.join(worktree), args)
            .expect("a git call")
    }

    /// The remote, merge ref, and push default that `worktree` reads for `branch`.
    fn upstream(&self, worktree: &str, branch: &str) -> [Option<String>; 3] {
        let git = Git::new(&self.tree).expect("git");
        let path = self.root.join(worktree);
        [
            format!("branch.{branch}.remote"),
            format!("branch.{branch}.merge"),
            "push.default".to_owned(),
        ]
        .map(|key| git.setting(&path, &key).expect("a setting"))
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
}

const NOTHING: [Option<String>; 3] = [None, None, None];

fn connected(branch: &str) -> [Option<String>; 3] {
    [
        "origin".to_owned(),
        format!("refs/heads/{branch}"),
        "upstream".to_owned(),
    ]
    .map(Some)
}

fn at(env: &str, repo: &str) -> Value {
    json!({"env": env, "repo": repo})
}

#[track_caller]
fn succeeded(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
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
fn each_matched_worktree_follows_a_branch_origin_does_not_have_and_the_document_lists_them() {
    let fixture = Fixture::new();
    let remotes = snapshot(&fixture.tree.root().join("remotes"));

    let document = fixture
        .connect(&["alpha/*", "feat/x", "--json"])
        .document("connect");

    assert_eq!(
        document,
        json!({
            "patterns": ["alpha/*"],
            "feature_branch": "feat/x",
            "connected": [at("alpha", "api"), at("alpha", "web"), at("alpha", "lib")],
            "count": 3,
            "failed": null,
            "unattempted": [],
            "skipped_pinned": [at("alpha", "docs")],
            "missing": [],
        })
    );
    for repo in ["api", "web", "lib"] {
        assert_eq!(
            fixture.upstream(&format!("alpha/{repo}"), "alpha"),
            connected("feat/x"),
            "{repo}"
        );
    }
    assert_eq!(fixture.upstream("alpha/docs", "alpha"), NOTHING);
    assert_eq!(snapshot(&fixture.tree.root().join("remotes")), remotes);
}

#[test]
fn the_text_gives_the_connected_worktrees_and_then_the_skipped_pinned_ones() {
    let fixture = Fixture::new();

    let ended = fixture.connect(&["alpha/api", "alpha/d*", "feat/x"]);

    succeeded(&ended);
    assert_eq!(
        ended.stdout,
        "✓ Connected 1 worktree(s) → feat/x\n  alpha/api\n  skipped (pinned): alpha/docs\n"
    );
    assert_eq!(ended.stderr, "");
}

#[test]
fn a_match_of_pinned_worktrees_alone_is_not_reported_as_no_match() {
    let fixture = Fixture::new();

    let pinned = fixture.connect(&["alpha/docs", "feat/x"]);
    let nothing = fixture.connect(&["nomatch*/x", "alpha/zz*", "feat/x"]);

    succeeded(&pinned);
    assert_eq!(pinned.stdout, "  skipped (pinned): alpha/docs\n");
    assert_eq!(fixture.upstream("alpha/docs", "alpha"), NOTHING);
    succeeded(&nothing);
    assert_eq!(
        nothing.stdout,
        "No worktrees matched: nomatch*/x alpha/zz*\n"
    );
    assert_eq!(nothing.stderr, "");
}

#[test]
fn a_detached_worktree_gets_the_settings_of_its_env_with_a_warning_and_stays_detached() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["checkout", "--detach"]);

    let ended = fixture.connect(&["alpha/api", "feat/y"]);

    succeeded(&ended);
    assert_eq!(
        ended.stderr,
        "api is detached; writing branch.alpha.* without attaching HEAD: the worktree stays detached \
         and untracked until something attaches it\n"
    );
    assert_eq!(fixture.upstream("alpha/api", "alpha"), connected("feat/y"));
    assert_eq!(
        fixture.git("alpha/api", &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD\n"
    );
}

#[test]
fn the_branch_checked_out_is_the_one_configured() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["checkout", "-q", "-b", "topic/one.two"]);

    succeeded(&fixture.connect(&["alpha/api", "feat/x"]));

    assert_eq!(
        fixture.upstream("alpha/api", "topic/one.two"),
        connected("feat/x")
    );
    assert_eq!(fixture.upstream("alpha/api", "alpha")[..2], [None, None]);
}

#[test]
fn a_write_that_fails_stops_the_run_and_what_was_written_stays() {
    let fixture = Fixture::new();
    fixture.lock_config("web");

    let ended = fixture.connect(&["alpha/*", "feat/x", "--json"]);

    reported(&ended);
    assert_eq!(ended.stderr, "");
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_eq!(document["connected"], json!([at("alpha", "api")]));
    assert_eq!(document["count"], 1);
    assert_eq!(document["failed"]["env"], "alpha");
    assert_eq!(document["failed"]["repo"], "web");
    let error = document["failed"]["error"].as_str().expect("an error");
    assert!(
        error.contains("web") && error.contains("branch.alpha.remote"),
        "{error}"
    );
    assert_eq!(document["unattempted"], json!([at("alpha", "lib")]));
    assert_eq!(document["skipped_pinned"], json!([at("alpha", "docs")]));
    assert_eq!(fixture.upstream("alpha/api", "alpha"), connected("feat/x"));
    assert_eq!(fixture.upstream("alpha/lib", "alpha"), NOTHING);

    let human = fixture.connect(&["alpha/*", "feat/x"]);

    reported(&human);
    assert_eq!(
        human.stdout,
        "✓ Connected 1 worktree(s) → feat/x\n  alpha/api\n  skipped (pinned): alpha/docs\n"
    );
    assert!(human.stderr.starts_with("alpha/web: "), "{}", human.stderr);
    assert!(
        human.stderr.ends_with("\nnot attempted: alpha/lib\n"),
        "{}",
        human.stderr
    );
}

#[test]
fn a_failure_of_the_first_worktree_writes_no_header() {
    let fixture = Fixture::new();
    fixture.lock_config("api");

    let ended = fixture.connect(&["alpha/api", "alpha/web", "alpha/lib", "feat/x"]);

    reported(&ended);
    assert_eq!(ended.stdout, "");
    assert!(
        ended
            .stderr
            .ends_with("\nnot attempted: alpha/web, alpha/lib\n"),
        "{}",
        ended.stderr
    );
}

#[test]
fn an_absent_worktree_is_warned_and_named_and_the_run_goes_on() {
    let fixture = Fixture::new();
    std::fs::remove_dir_all(fixture.root.join("alpha/api")).expect("a removal");

    let ended = fixture.connect(&["alpha/*", "feat/z", "--json"]);

    succeeded(&ended);
    assert_eq!(
        ended.stderr,
        "warning: alpha/api — missing on disk (run `winter-workspace env create alpha`)\n"
    );
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_eq!(
        document["missing"],
        json!([{"env": "alpha", "repo": "api", "reason": "absent"}])
    );
    assert_eq!(
        document["connected"],
        json!([at("alpha", "web"), at("alpha", "lib")])
    );
}

#[test]
fn an_unknown_environment_or_a_missing_branch_changes_nothing() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.root);

    let unknown = fixture.connect(&["alpha", "nope/api", "feat/x"]);
    let alone = fixture.connect(&["feat/x"]);

    let ended = unknown.wrote_nothing(1, "an unknown env");
    assert!(
        matches!(
            &ended,
            Termination::Command(error)
                if matches!(**error, CommandError::Selection(SelectionError::UnknownEnv { .. }))
        ),
        "{ended:?}"
    );
    let ended = alone.wrote_nothing(1, "one token");
    assert!(matches!(ended, Termination::Command(_)), "{ended:?}");
    assert_eq!(snapshot(&fixture.root), before);
}
