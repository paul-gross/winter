//! `ws push`: worktrees and standalones of a fixture workspace pushed to remotes of their own through the
//! host's git, asserting the rows, the refs of each side, and the git calls made.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, PinnedScopeError, ScopeError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

/// A workspace of the projects `api`, `web`, and the pinned `docs`, each with a worktree in `alpha` and
/// `beta` that tracks nothing, and of the standalones `lib`, which follows `origin/main`, and `tool`, held at
/// the tag `v1`.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
    [[project_repository]]\nname = \"docs\"\npinned = true\n\n\
    [[standalone_repository]]\nname = \"lib\"\n\n\
    [[standalone_repository]]\nname = \"tool\"\nref = \"v1\"\n";

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let envs = ["alpha", "beta"];
        let tagged = CommitSpec {
            tag: Some("v1".to_owned()),
            ..commit("seed", "README")
        };
        let root = WorkspaceBuilder::new(&tree)
            .config(CONFIG)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs)
            .seeded_project("docs", &envs)
            .remote("lib", vec![commit("seed", "README")])
            .remote("tool", vec![tagged])
            .build()
            .expect("a workspace")
            .root;
        let fixture = Self { tree, root };
        for name in ["lib", "tool"] {
            fixture
                .git_support()
                .clone_remote(name, &fixture.root.join(name))
                .expect("a clone");
        }
        fixture.git("tool", &["checkout", "--quiet", "--detach", "v1"]);
        fixture
    }

    fn git_support(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn git(&self, repository: &str, args: &[&str]) -> String {
        self.git_support()
            .run(&self.root.join(repository), args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn rev(&self, repository: &str, rev: &str) -> String {
        self.git(repository, &["rev-parse", rev])
    }

    fn head(&self, repository: &str) -> String {
        self.rev(repository, "HEAD")
    }

    /// The commit `branch` of the remote `name` is at, `None` when it has no such branch.
    fn published(&self, name: &str, branch: &str) -> Option<String> {
        let remote = self.tree.root().join("remotes").join(format!("{name}.git"));
        let refs = self
            .git_support()
            .run(
                &remote,
                &["for-each-ref", "--format=%(objectname) %(refname)"],
            )
            .expect("the refs");
        let wanted = format!(" refs/heads/{branch}");
        refs.lines()
            .find_map(|line| line.strip_suffix(&wanted).map(str::to_owned))
    }

    /// Makes the branch of `worktree` track `branch` of `origin`, as `ws connect` does.
    fn connect(&self, worktree: &str, branch: &str) {
        let on = self.git(worktree, &["symbolic-ref", "--short", "HEAD"]);
        let merge = format!("refs/heads/{branch}");
        self.git(
            worktree,
            &["config", &format!("branch.{on}.remote"), "origin"],
        );
        self.git(worktree, &["config", &format!("branch.{on}.merge"), &merge]);
        self.git(worktree, &["config", "push.default", "upstream"]);
    }

    /// Makes a commit of the file `file` on the checked-out branch of `repository`, and answers its id.
    fn commit_in(&self, repository: &str, file: &str) -> String {
        self.git_support()
            .commit(&self.root.join(repository), &commit(file, file))
            .expect("a commit")
    }

    /// Writes the shell script `body` to `relative` in the tree, and answers its path.
    fn executable(&self, relative: &str, body: &str) -> PathBuf {
        let path = self.tree.root().join(relative);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("a script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("an executable");
        path
    }

    fn record_git(&self) {
        stand_in_git::record(&self.tree, "");
    }

    fn calls(&self) -> Vec<(String, String)> {
        stand_in_git::calls(&self.tree, &self.root)
    }

    /// The calls whose first argument is `subcommand`, each as `<directory>|<arguments>`.
    fn called(&self, subcommand: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|(_, args)| args.split(' ').next() == Some(subcommand))
            .map(|(cwd, args)| format!("{cwd}|{args}"))
            .collect()
    }

    fn invocation(&self, args: &[&str]) -> InProcess {
        InProcess::new(&[&["ws", "push"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
    }

    fn push(&self, args: &[&str]) -> Ended {
        self.invocation(args).run()
    }

    /// The document of a `--json` run with `args`, and its ending.
    fn document(&self, args: &[&str]) -> (Value, Ended) {
        let ended = self.push(&[&["--json"], args].concat());
        let document = serde_json::from_str(&ended.stdout)
            .unwrap_or_else(|error| panic!("{error}: {:?} {}", ended.stdout, ended.stderr));
        (document, ended)
    }
}

fn commit(message: &str, file: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

/// The outcome of a repository that was not pushed and has nothing to tell.
fn unpushed(repo: &str, status: &str) -> Value {
    json!({
        "repo_name": repo, "pushed": false, "commits": 0, "error": null, "local_ff": null,
        "status": status,
    })
}

/// The outcome of a repository that was pushed.
fn pushed(repo: &str, commits: u64, local_ff: Value) -> Value {
    json!({
        "repo_name": repo, "pushed": true, "commits": commits, "error": null, "local_ff": local_ff,
        "status": "pushed",
    })
}

fn advanced(branch: &str, commits: u64) -> Value {
    json!({"branch": branch, "advanced": true, "commits": commits, "skipped_reason": null})
}

fn left(branch: &str, reason: &str) -> Value {
    json!({"branch": branch, "advanced": false, "commits": 0, "skipped_reason": reason})
}

/// The rows of the one environment of a document.
fn rows(document: &Value) -> Value {
    assert_eq!(
        document["envs"].as_array().map(Vec::len),
        Some(1),
        "{document}"
    );
    document["envs"][0]["repos"].clone()
}

#[test]
fn a_connected_worktree_creates_the_branch_origin_lacks_and_counts_its_commits() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "one");
    let head = fixture.commit_in("alpha/api", "two");
    fixture.record_git();

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(rows(&document), json!([pushed("api", 2, Value::Null)]));
    assert_eq!(fixture.published("api", "feat/x"), Some(head));
    assert_eq!(
        fixture.called("push"),
        ["alpha/api|push -u origin HEAD:refs/heads/feat/x"]
    );
}

#[test]
fn a_worktree_with_nothing_ahead_is_up_to_date_and_runs_no_push() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.record_git();

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(rows(&document), json!([unpushed("api", "up_to_date")]));
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

#[test]
fn a_worktree_with_commits_and_no_upstream_fails_the_run_with_the_advice_to_connect() {
    let fixture = Fixture::new();
    fixture.commit_in("alpha/api", "one");
    fixture.record_git();

    let (document, ended) = fixture.document(&["alpha/api"]);

    assert!(matches!(ended.termination, Termination::Reported));
    assert_eq!(
        rows(&document),
        json!([{
            "repo_name": "api", "pushed": false, "commits": 0,
            "error": "no upstream — run `winter ws connect` first", "local_ff": null,
            "status": "no_upstream",
        }])
    );
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

#[test]
fn a_published_branch_level_with_its_upstream_and_ahead_of_main_is_up_to_date() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "one");
    fixture
        .push(&["alpha/api"])
        .assert_success("the first push");
    fixture.record_git();

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(rows(&document), json!([unpushed("api", "up_to_date")]));
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

/// Gives `alpha/docs` the upstream `origin/main` and a commit.
fn commit_pinned(fixture: &Fixture, file: &str) -> String {
    fixture.connect("alpha/docs", "main");
    fixture.commit_in("alpha/docs", file)
}

#[test]
fn a_pinned_worktree_with_commits_is_a_skipped_row_beside_a_pushed_one() {
    let fixture = Fixture::new();
    commit_pinned(&fixture, "pinned");
    let seed = fixture.published("docs", "main");
    fixture.connect("alpha/web", "feat/x");
    fixture.commit_in("alpha/web", "one");

    let document = fixture.push(&["--json", "alpha"]).document("ws push");
    assert_eq!(
        rows(&document),
        json!([
            unpushed("api", "up_to_date"),
            pushed("web", 1, Value::Null),
            unpushed("docs", "skipped_pinned"),
        ])
    );
    assert_eq!(document["skipped"], json!([]));
    assert_eq!(fixture.published("docs", "main"), seed);
}

#[test]
fn only_pinned_worktrees_selected_skip_the_environment_and_fail_the_run() {
    let fixture = Fixture::new();
    commit_pinned(&fixture, "pinned");
    fixture.record_git();

    let (document, ended) = fixture.document(&["*/docs"]);

    assert!(matches!(ended.termination, Termination::Reported));
    // `beta/docs` has nothing, so `beta` is left out.
    assert_eq!(document["envs"], json!([]));
    assert_eq!(
        document["skipped"],
        json!([{
            "env": "alpha",
            "reason": "1 pinned repo(s) with commits skipped — use --include-pinned or --only-pinned",
        }])
    );
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

#[test]
fn a_pinned_scope_pushes_a_pinned_worktree_to_what_it_tracks() {
    for option in ["--include-pinned", "--only-pinned"] {
        let fixture = Fixture::new();
        let head = commit_pinned(&fixture, "pinned");
        fixture.record_git();

        let document = fixture
            .push(&["--json", "alpha/docs", option])
            .document("ws push");
        // The source checkout was level with the remote before the push, so it follows.
        assert_eq!(
            rows(&document),
            json!([pushed("docs", 1, advanced("main", 1))]),
            "{option}"
        );
        assert_eq!(fixture.published("docs", "main"), Some(head.clone()));
        assert_eq!(fixture.head("projects/docs"), head);
        assert_eq!(fixture.called("push"), ["alpha/docs|push origin"]);
        assert_eq!(
            fixture.called("merge"),
            ["projects/docs|merge --ff-only refs/remotes/origin/main"]
        );
    }
}

/// Publishes `feat/x` from `alpha/api` and gives the source checkout of `api` a local copy of it.
fn with_local_copy(fixture: &Fixture) {
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "first");
    fixture
        .push(&["alpha/api"])
        .assert_success("the first push");
    fixture.git("projects/api", &["fetch", "--quiet", "origin"]);
    fixture.git(
        "projects/api",
        &["branch", "--quiet", "feat/x", "origin/feat/x"],
    );
    fixture.commit_in("alpha/api", "second");
}

#[test]
fn a_local_copy_that_matched_the_remote_is_moved_with_its_old_value() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    let before = fixture.rev("projects/api", "refs/heads/feat/x");
    let head = fixture.head("alpha/api");
    fixture.record_git();

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, advanced("feat/x", 1))])
    );
    assert_eq!(fixture.rev("projects/api", "refs/heads/feat/x"), head);
    assert_eq!(
        fixture.called("update-ref"),
        [format!(
            "projects/api|update-ref refs/heads/feat/x {head} {before}"
        )]
    );
}

#[test]
fn a_local_copy_with_a_commit_of_its_own_is_not_in_sync() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    fixture.git("projects/api", &["checkout", "--quiet", "feat/x"]);
    let own = fixture.commit_in("projects/api", "own");
    fixture.git("projects/api", &["checkout", "--quiet", "main"]);

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, left("feat/x", "not in sync"))])
    );
    assert_eq!(fixture.rev("projects/api", "refs/heads/feat/x"), own);
}

#[test]
fn a_local_copy_held_by_a_dirty_checkout_is_left() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    fixture.git("projects/api", &["checkout", "--quiet", "feat/x"]);
    fs::write(fixture.root.join("projects/api/README"), "changed\n").expect("a change");
    let before = fixture.head("projects/api");

    let document = fixture.push(&["--json", "alpha/api"]).document("ws push");
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, left("feat/x", "dirty"))])
    );
    assert_eq!(fixture.head("projects/api"), before);
}

#[test]
fn a_fast_forward_that_git_fails_is_skipped_and_the_row_stays_pushed() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    fixture.git("projects/api", &["checkout", "--quiet", "feat/x"]);
    let before = fixture.head("projects/api");
    stand_in_git::record(
        &fixture.tree,
        "case \"$*\" in 'merge --ff-only'*) exit 3;; esac",
    );

    let (document, ended) = fixture.document(&["alpha/api"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, left("feat/x", "ff failed"))])
    );
    assert_eq!(fixture.head("projects/api"), before);
    assert!(
        ended
            .stderr
            .starts_with("local fast-forward failed for api\n  $ git merge --ff-only"),
        "{}",
        ended.stderr
    );
}

#[test]
fn a_refused_push_fails_its_row_while_the_others_go_on() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "one");
    fixture.connect("alpha/web", "feat/x");
    fixture.commit_in("alpha/web", "one");
    let gone = fixture.tree.root().join("remotes/gone.git");
    fixture.git(
        "alpha/api",
        &["remote", "set-url", "origin", &gone.to_string_lossy()],
    );

    let (document, ended) = fixture.document(&["alpha"]);

    assert!(matches!(ended.termination, Termination::Reported));
    let rows = rows(&document);
    assert_eq!(rows[0]["status"], "failed");
    let error = rows[0]["error"].as_str().expect("an error");
    assert!(
        error.starts_with("push failed for api\n  $ git push -u origin HEAD:refs/heads/feat/x\n"),
        "{error}"
    );
    assert_eq!(rows[1], pushed("web", 1, Value::Null));
    assert!(
        ended
            .stderr
            .starts_with("push failed for api\n  $ git push -u origin"),
        "{}",
        ended.stderr
    );
}

/// Makes the workspace a repository that is one commit ahead of its remote, which a push from a broken checkout
/// would publish were git left to search upward. Answers what the remote holds.
fn enclose(fixture: &Fixture) -> Option<String> {
    stand_in_git::enclose(&fixture.tree, &fixture.root);
    fixture.commit_in(".", "unpublished");
    fixture.published("root", "main")
}

/// Replaces `checkout` with a clone of the remote `name` of its own.
fn clone_over(fixture: &Fixture, name: &str, checkout: &str) {
    let path = fixture.root.join(checkout);
    fs::remove_dir_all(&path).expect("a removal");
    fixture
        .git_support()
        .clone_remote(name, &path)
        .expect("a clone");
}

fn damage(fixture: &Fixture, checkout: &str) {
    let head = fixture.root.join(checkout).join(".git/HEAD");
    fs::write(head, "junk\n").expect("a damaged HEAD");
}

#[test]
fn a_checkout_git_does_not_accept_fails_and_pushes_nothing_from_the_repository_around_it() {
    for (checkout, args) in [("lib", "--standalone"), ("alpha/api", "alpha/api")] {
        let fixture = Fixture::new();
        if checkout == "alpha/api" {
            clone_over(&fixture, "api", checkout);
        }
        damage(&fixture, checkout);
        let published = enclose(&fixture);
        fixture.record_git();

        let (document, ended) = fixture.document(&[args]);

        assert!(matches!(ended.termination, Termination::Reported));
        let row = if checkout == "lib" {
            document["standalone"][0].clone()
        } else {
            rows(&document)[0].clone()
        };
        assert_eq!(row["status"], "failed", "{checkout}");
        let error = row["error"].as_str().expect("an error");
        assert!(error.starts_with("checkout at "), "{checkout}: {error}");
        assert_eq!(fixture.called("push"), Vec::<String>::new(), "{checkout}");
        assert_eq!(fixture.published("root", "main"), published, "{checkout}");
    }
}

#[test]
fn a_source_checkout_git_does_not_accept_is_not_moved_through_the_repository_around_it() {
    let fixture = Fixture::new();
    // A clone of its own, so that the worktree stands when the source checkout does not.
    clone_over(&fixture, "api", "alpha/api");
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "first");
    fixture
        .push(&["alpha/api"])
        .assert_success("the first push");
    fixture.commit_in("alpha/api", "second");
    damage(&fixture, "projects/api");
    enclose(&fixture);

    let (document, ended) = fixture.document(&["alpha/api"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, left("feat/x", "ff failed"))])
    );
    assert!(ended.stderr.starts_with("checkout at "), "{}", ended.stderr);
}

#[test]
fn a_worktree_that_tracks_another_remote_has_no_destination() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.git("alpha/api", &["config", "branch.alpha.remote", "elsewhere"]);
    fixture.commit_in("alpha/api", "one");
    fixture.record_git();

    let (document, ended) = fixture.document(&["alpha/api"]);

    assert!(matches!(ended.termination, Termination::Reported));
    assert_eq!(rows(&document)[0]["status"], "no_upstream");
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

#[test]
fn all_pushes_the_matched_worktrees_and_then_the_standalones() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    let worktree = fixture.commit_in("alpha/api", "one");
    let standalone = fixture.commit_in("lib", "one");
    fixture.record_git();

    let document = fixture
        .push(&["--json", "--all", "alpha/api"])
        .document("ws push --all");

    assert_eq!(rows(&document), json!([pushed("api", 1, Value::Null)]));
    assert_eq!(
        document["standalone"],
        json!([pushed("lib", 1, Value::Null), unpushed("tool", "held_pin")])
    );
    assert_eq!(fixture.published("api", "feat/x"), Some(worktree));
    assert_eq!(fixture.published("lib", "main"), Some(standalone));
    assert_eq!(
        fixture.called("push"),
        [
            "alpha/api|push -u origin HEAD:refs/heads/feat/x",
            "lib|push origin"
        ]
    );
}

/// Stops a rebase of the checked-out branch of `checkout` after its first commit is replayed.
fn stop_a_rebase(fixture: &Fixture, checkout: &str) {
    let path = fixture.root.join(checkout);
    let stopped = fixture
        .git_support()
        .run(&path, &["rebase", "--exec", "false", "HEAD~1"]);
    assert!(stopped.is_err(), "the rebase went through");
}

#[test]
fn a_local_copy_that_is_being_rebased_or_bisected_is_left_where_it_is() {
    for operation in ["rebase", "bisect"] {
        let fixture = Fixture::new();
        with_local_copy(&fixture);
        let side = fixture.tree.root().join("side");
        let side = side.to_string_lossy();
        fixture.git(
            "projects/api",
            &["worktree", "add", "--quiet", &side, "feat/x"],
        );
        let before = fixture.rev("projects/api", "refs/heads/feat/x");
        if operation == "rebase" {
            stop_a_rebase(&fixture, &side);
        } else {
            fixture.git(&side, &["bisect", "start", "HEAD", "HEAD~1"]);
            fixture.git(&side, &["checkout", "--quiet", "--detach"]);
        }

        let (document, ended) = fixture.document(&["alpha/api"]);

        assert!(matches!(ended.termination, Termination::Success));
        assert_eq!(
            rows(&document),
            json!([pushed("api", 1, left("feat/x", "ff failed"))]),
            "{operation}"
        );
        assert_eq!(
            fixture.rev("projects/api", "refs/heads/feat/x"),
            before,
            "{operation}"
        );
        assert_eq!(
            ended.stderr,
            "local fast-forward failed for api: feat/x is being rebased or bisected\n",
            "{operation}"
        );
    }
}

#[test]
fn a_local_copy_held_by_a_worktree_that_is_gone_is_left_and_warned() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    let side = fixture.tree.root().join("side");
    fixture.git(
        "projects/api",
        &[
            "worktree",
            "add",
            "--quiet",
            &side.to_string_lossy(),
            "feat/x",
        ],
    );
    fs::remove_dir_all(&side).expect("a removal");

    let (document, ended) = fixture.document(&["alpha/api"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        rows(&document),
        json!([pushed("api", 1, left("feat/x", "ff failed"))])
    );
    assert!(
        ended.stderr.starts_with(
            "local fast-forward failed for api: the worktree that holds feat/x is gone: "
        ),
        "{}",
        ended.stderr
    );
}

#[test]
fn a_local_branch_named_like_a_remote_one_does_not_stand_in_for_it() {
    let fixture = Fixture::new();
    with_local_copy(&fixture);
    commit_pinned(&fixture, "pinned");
    fixture.git("projects/api", &["branch", "origin/feat/x", "main"]);
    fixture.git("projects/docs", &["branch", "origin/main", "alpha"]);

    let (document, ended) = fixture.document(&["alpha/api", "alpha/docs", "--include-pinned"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        rows(&document),
        json!([
            pushed("api", 1, advanced("feat/x", 1)),
            pushed("docs", 1, advanced("main", 1)),
        ])
    );
}

#[test]
fn a_standalone_held_at_a_tag_does_not_fail_the_run_and_one_ahead_is_pushed() {
    let fixture = Fixture::new();
    let head = fixture.commit_in("lib", "one");
    fixture.commit_in("tool", "one");
    fixture.record_git();

    let document = fixture
        .push(&["--json", "--standalone"])
        .document("ws push");
    assert_eq!(
        document,
        json!({
            "envs": [],
            "standalone": [pushed("lib", 1, Value::Null), unpushed("tool", "held_pin")],
            "skipped": [],
            "missing": [],
        })
    );
    assert_eq!(fixture.published("lib", "main"), Some(head));
    assert_eq!(fixture.called("push"), ["lib|push origin"]);
}

#[test]
fn a_standalone_level_or_with_no_upstream_runs_no_push() {
    let fixture = Fixture::new();
    fixture.record_git();

    let level = fixture
        .push(&["--json", "--standalone"])
        .document("ws push");
    assert_eq!(level["standalone"][0], unpushed("lib", "up_to_date"));

    fixture.git("lib", &["branch", "--unset-upstream"]);
    let (alone, ended) = fixture.document(&["--standalone"]);

    assert!(matches!(ended.termination, Termination::Reported));
    assert_eq!(alone["standalone"][0]["status"], "no_upstream");
    assert_eq!(
        alone["standalone"][0]["error"],
        "no upstream — set one with `git branch --set-upstream-to`"
    );
    assert_eq!(fixture.called("push"), Vec::<String>::new());
}

#[test]
fn an_absent_standalone_is_warned_named_as_missing_and_given_no_git() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.root.join("lib")).expect("a removal");
    fixture.record_git();

    let (document, ended) = fixture.document(&["--standalone"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        document["missing"],
        json!([{"env": "standalone", "repo": "lib", "reason": "absent"}])
    );
    assert_eq!(
        ended.stderr,
        "warning: standalone/lib — missing on disk (run `winter ws init`)\n"
    );
    let below: Vec<String> = fixture.calls().into_iter().map(|(cwd, _)| cwd).collect();
    assert!(below.iter().all(|cwd| cwd == "tool"), "{below:?}");
}

#[test]
fn a_push_to_a_remote_that_never_answers_fails_within_the_bound() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "one");
    // Git hands the host to the stand-in, so no name is resolved.
    fixture.git(
        "alpha/api",
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://fixture.invalid/api.git",
        ],
    );
    let ssh = fixture.executable("bin/slow-ssh", "exec sleep 60");
    let started = Instant::now();

    let ended = fixture
        .invocation(&["--json", "alpha/api"])
        .env("GIT_SSH_COMMAND", &ssh.to_string_lossy())
        .env("WINTER_GIT_TIMEOUT_S", "0.2")
        .run();

    // Three attempts of 0.2 s and delays of at most 1.5 s and 3 s.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
    assert!(matches!(ended.termination, Termination::Reported));
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    let row = &rows(&document)[0];
    assert_eq!(row["status"], "failed");
    let error = row["error"].as_str().expect("an error");
    assert!(error.contains("Timeout: the command"), "{error}");
    assert_eq!(
        ended.stderr.matches("transient git error").count(),
        2,
        "{}",
        ended.stderr
    );
}

#[test]
fn a_git_that_cannot_be_started_ends_the_run_with_no_result() {
    let fixture = Fixture::new();
    let nowhere = fixture.tree.root().join("nowhere");

    let ended = fixture
        .invocation(&["--json"])
        .env("PATH", &nowhere.to_string_lossy())
        .run();

    assert!(
        matches!(ended.termination, Termination::Internal(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
}

#[test]
fn the_refused_arguments_write_nothing_and_start_no_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let cases: [(&[&str], &str); 5] = [
        (
            &["--standalone", "alpha"],
            "PATTERNS cannot be combined with --standalone",
        ),
        (
            &["--standalone", "--include-pinned"],
            "--include-pinned / --only-pinned cannot be combined with --standalone (standalone repos \
             aren't pinned)",
        ),
        (
            &["--standalone", "--all"],
            "--standalone and --all are mutually exclusive",
        ),
        (
            &["--include-pinned", "--only-pinned"],
            "--include-pinned and --only-pinned are mutually exclusive",
        ),
        (&["a/b/c"], "a/b/c"),
    ];
    for (args, expected) in cases {
        let ended = fixture.push(args);

        assert!(
            matches!(
                &ended.termination,
                Termination::Command(error) if error.to_string().contains(expected)
                    && matches!(
                        **error,
                        CommandError::Scope(
                            ScopeError::PatternsWithStandalone | ScopeError::StandaloneWithAll
                        ) | CommandError::PinnedScope(
                            PinnedScopeError::PinnedWithStandalone
                                | PinnedScopeError::IncludeWithOnly
                        ) | CommandError::Selection(_)
                    )
            ),
            "{args:?}: {:?}",
            ended.termination
        );
        assert_eq!(
            (ended.stdout.as_str(), ended.termination.exit_code()),
            ("", 1),
            "{args:?}"
        );
    }
    assert_eq!(fixture.calls(), Vec::new());
}

#[test]
fn a_text_run_shows_a_table_and_how_it_ended() {
    let fixture = Fixture::new();
    fixture.connect("alpha/api", "feat/x");
    fixture.commit_in("alpha/api", "one");

    let ended = fixture.push(&["alpha/api", "alpha/web"]);

    ended.assert_success("ws push");
    assert_eq!(
        ended.stdout,
        "REPO  PUSHED      COMMITS\n\
         api   yes         1\n\
         web   up to date  0\n\
         \n✓ push complete\n"
    );
    assert_eq!(
        ended.announced,
        Some(vec!["ws".to_owned(), "push".to_owned()])
    );

    let quiet = fixture.push(&[]);

    quiet.assert_success("a quiet run");
    assert_eq!(quiet.stdout, "No repos with commits to push\n");
}
