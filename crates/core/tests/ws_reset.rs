//! `ws reset` through its command, against the host's git in fixture workspaces: what each mode moves and
//! keeps, what refuses a run before anything moves, when it asks, and how a run git fails in ends.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{
    CommandError, HistoryError, RefTokenError, SelectionError, SplitError, Termination,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

const CONFIG: &str = "\
env_aliases = [\"alpha\", \"beta\"]
main_branch = \"main\"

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

/// A workspace of the projects of `CONFIG`. Each remote has two commits on `main`: the first holds `README`
/// with `one` and the file `blocker`; the second changes `README` to `two` and removes `blocker`. `alpha` has a
/// worktree of every project and `beta` of every one but `lib`, each on the branch of its environment at the
/// second commit.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let first = CommitSpec {
            message: "first".to_owned(),
            files: vec![
                ("README".to_owned(), b"one\n".to_vec()),
                ("blocker".to_owned(), b"tracked\n".to_vec()),
            ],
            ..CommitSpec::default()
        };
        let second = CommitSpec {
            message: "second".to_owned(),
            files: vec![("README".to_owned(), b"two\n".to_vec())],
            delete: vec!["blocker".to_owned()],
            ..CommitSpec::default()
        };
        let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
        for project in ["api", "web", "lib", "docs"] {
            builder = builder
                .remote(project, vec![first.clone(), second.clone()])
                .project(project)
                .env_worktree("alpha", project);
            if project != "lib" {
                builder = builder.env_worktree("beta", project);
            }
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    fn invocation(&self, args: &[&str]) -> InProcess {
        InProcess::new(&[&["ws", "reset"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
    }

    fn reset(&self, args: &[&str]) -> Ended {
        self.invocation(args).run()
    }

    fn answering(&self, args: &[&str], stdin: &str) -> Ended {
        self.invocation(args).stdin(stdin.as_bytes()).run()
    }

    fn git(&self, directory: &str, args: &[&str]) -> String {
        let git = Git::new(&self.tree).expect("git");
        git.run(&self.root.join(directory), args)
            .expect("a git call")
            .trim_end()
            .to_owned()
    }

    fn head(&self, worktree: &str) -> String {
        self.git(worktree, &["rev-parse", "HEAD"])
    }

    fn write(&self, file: &str, content: &str) {
        fs::write(self.root.join(file), content).expect("a file");
    }

    fn read(&self, file: &str) -> Option<String> {
        fs::read_to_string(self.root.join(file)).ok()
    }

    fn commit(&self, worktree: &str, file: &str) -> String {
        self.write(&format!("{worktree}/{file}"), "local\n");
        self.git(worktree, &["add", file]);
        self.git(worktree, &["commit", "--quiet", "-m", "local"]);
        self.head(worktree)
    }

    /// Makes the branch of `env` in `project` follow `origin/main`.
    fn connect(&self, env: &str, project: &str) {
        let source = format!("projects/{project}");
        self.git(
            &source,
            &["config", &format!("branch.{env}.remote"), "origin"],
        );
        self.git(
            &source,
            &["config", &format!("branch.{env}.merge"), "refs/heads/main"],
        );
    }

    /// What the configuration of `project` says of branches.
    fn tracking(&self, project: &str) -> String {
        self.git(
            &format!("projects/{project}"),
            &["config", "--get-regexp", "^branch\\."],
        )
    }

    /// The names `git diff` lists in `worktree`, of the index under `--cached` and else of the files.
    fn changed(&self, worktree: &str, args: &[&str]) -> String {
        self.git(worktree, &[&["diff", "--name-only"], args].concat())
    }
}

fn started(r#ref: &str, mode: &str, dry_run: bool) -> Value {
    json!({"type": "reset_started", "ref": r#ref, "mode": mode, "dry_run": dry_run})
}

fn row(env: &str, repo: &str, result: &str, r#ref: &str, previous: Option<&str>) -> Value {
    json!({
        "type": "repo_reset", "env": env, "repo": repo, "result": result, "ref": r#ref,
        "previous": previous, "error": null,
    })
}

fn completed(success: bool) -> Value {
    json!({"type": "reset_completed", "success": success})
}

#[test]
fn each_mode_moves_the_pointer_and_what_it_names_and_leaves_tracking_attachment_and_untracked_files()
 {
    for (flag, mode, cached, unstaged, readme) in [
        ("--soft", "soft", "README\nblocker", "", "two\n"),
        ("--mixed", "mixed", "", "README\nblocker", "two\n"),
        ("--hard", "hard", "", "", "one\n"),
    ] {
        let fixture = Fixture::new();
        fixture.connect("alpha", "api");
        fixture.git("alpha/web", &["checkout", "--quiet", "--detach"]);
        fixture.write("alpha/api/untracked", "kept\n");
        fixture.write("alpha/web/untracked", "kept\n");
        let tracking = fixture.tracking("api");
        let old = fixture.head("alpha/api");
        let old_web = fixture.head("alpha/web");
        let target = fixture.git("alpha/api", &["rev-parse", "HEAD~1"]);

        // `--force`, since two worktrees would ask under `--hard`.
        let events = fixture
            .reset(&[
                "alpha/api",
                "alpha/web",
                "HEAD~1",
                flag,
                "--force",
                "--json",
            ])
            .events(0, mode);

        assert_eq!(
            events,
            [
                started("HEAD~1", mode, false),
                row("alpha", "api", "reset", "HEAD~1", Some(&old)),
                row("alpha", "web", "reset", "HEAD~1", Some(&old_web)),
                completed(true),
            ],
            "{mode}"
        );
        assert_eq!(fixture.head("alpha/api"), target, "{mode}");
        for worktree in ["alpha/api", "alpha/web"] {
            assert_eq!(fixture.changed(worktree, &["--cached"]), cached, "{mode}");
            assert_eq!(fixture.changed(worktree, &[]), unstaged, "{mode}");
            assert_eq!(
                fixture.read(&format!("{worktree}/README")).as_deref(),
                Some(readme),
                "{mode}"
            );
            assert_eq!(
                fixture.read(&format!("{worktree}/untracked")).as_deref(),
                Some("kept\n"),
                "{mode}"
            );
        }
        assert_eq!(fixture.tracking("api"), tracking, "{mode}");
        assert_eq!(
            fixture.git("alpha/api", &["rev-parse", "--abbrev-ref", "HEAD"]),
            "alpha"
        );
        assert_eq!(
            fixture.git("alpha/web", &["rev-parse", "--abbrev-ref", "HEAD"]),
            "HEAD",
            "{mode}"
        );
    }
}

#[test]
fn a_hard_reset_overwrites_an_untracked_file_in_the_way_and_keeps_the_others() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/blocker", "untracked\n");
    fixture.write("alpha/api/other", "untracked\n");

    let ended = fixture.reset(&["alpha/api", "HEAD~1", "--hard"]);

    ended.assert_success("a hard reset");
    assert_eq!(
        fixture.read("alpha/api/blocker").as_deref(),
        Some("tracked\n")
    );
    assert_eq!(
        fixture.read("alpha/api/other").as_deref(),
        Some("untracked\n")
    );
}

#[test]
fn a_hard_reset_refuses_dirt_and_unpushed_commits_moving_nothing_until_forced() {
    let fixture = Fixture::new();
    fixture.connect("alpha", "api");
    // The ref holds the unpushed commit, and the refusal stands all the same.
    let unpushed = fixture.commit("alpha/api", "local");
    fixture.write("alpha/web/README", "edited\n");
    let web = fixture.head("alpha/web");
    let args = ["alpha/api", "alpha/web", "HEAD", "--hard", "--json"];

    let events = fixture.answering(&args, "y\n");
    let (prompt, events_text) = events
        .stdout
        .split_once("Continue? [y/N]: ")
        .expect("a question");
    assert_eq!(
        prompt,
        "This will hard-reset 2 worktree(s): alpha/api, alpha/web\n"
    );
    assert_eq!(events.termination.exit_code(), 1);
    assert_eq!(
        parsed(events_text),
        [
            started("HEAD", "hard", false),
            row("alpha", "api", "refused-abandonment", "", None),
            row("alpha", "web", "refused-dirty", "", None),
            completed(false),
        ]
    );
    assert_eq!(fixture.head("alpha/api"), unpushed);
    assert_eq!(
        fixture.read("alpha/web/README").as_deref(),
        Some("edited\n")
    );

    let forced = fixture
        .reset(&[
            "alpha/api",
            "alpha/web",
            "HEAD~1",
            "--hard",
            "--force",
            "--json",
        ])
        .events(0, "forced");

    assert_eq!(forced[1]["result"], "reset");
    assert_eq!(forced[2]["result"], "reset");
    assert_ne!(fixture.head("alpha/api"), unpushed);
    assert_ne!(fixture.head("alpha/web"), web);
    assert_eq!(fixture.read("alpha/web/README").as_deref(), Some("one\n"));
}

#[test]
fn a_mixed_or_soft_reset_of_a_dirty_worktree_with_unpushed_commits_is_not_refused() {
    for flag in ["--mixed", "--soft"] {
        let fixture = Fixture::new();
        fixture.commit("alpha/api", "local");
        fixture.write("alpha/api/README", "edited\n");

        let ended = fixture.reset(&["alpha/api", "HEAD~1", flag]);

        ended.assert_success(flag);
        assert_eq!(
            fixture.read("alpha/api/README").as_deref(),
            Some("edited\n"),
            "{flag}"
        );
    }
}

#[test]
fn a_ref_missing_in_one_worktree_moves_neither_also_under_force() {
    for extra in [&[][..], &["--force"], &["--hard", "--force"]] {
        let fixture = Fixture::new();
        fixture.git("projects/api", &["branch", "only-api", "origin/main~1"]);
        let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];

        let events = fixture
            .reset(&[&["alpha/api", "alpha/web", "only-api", "--json"], extra].concat())
            .events(1, "a missing ref");

        assert_eq!(
            events[1..],
            [
                row("alpha", "web", "refused-missing-ref", "", None),
                completed(false)
            ],
            "{extra:?}"
        );
        assert_eq!(
            [fixture.head("alpha/api"), fixture.head("alpha/web")],
            heads
        );
    }
}

#[test]
fn a_missing_ref_is_reported_ahead_of_lost_work_and_its_worktree_is_checked_no_further() {
    let fixture = Fixture::new();
    fixture.git("projects/api", &["branch", "only-api", "origin/main~1"]);
    // `api` comes first among the targets; `web` lacks the ref and is dirty too.
    fixture.write("alpha/api/README", "edited\n");
    fixture.write("alpha/web/README", "edited\n");

    let events = fixture
        .answering(
            &[
                "alpha/api",
                "alpha/web",
                "only-api",
                "--hard",
                "--dry-run",
                "--json",
            ],
            "",
        )
        .events(1, "both kinds of refusal");

    assert_eq!(
        events[1..],
        [
            row("alpha", "web", "refused-missing-ref", "", None),
            row("alpha", "api", "refused-dirty", "", None),
            completed(false),
        ]
    );
}

#[test]
fn a_dry_run_runs_the_checks_and_reports_their_refusals() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/README", "edited\n");

    for (r#ref, result) in [("HEAD", "refused-dirty"), ("nosuch", "refused-missing-ref")] {
        let events = fixture
            .reset(&["alpha/api", r#ref, "--hard", "--dry-run", "--json"])
            .events(1, result);

        assert_eq!(
            events[1..],
            [row("alpha", "api", result, "", None), completed(false)]
        );
    }
}

#[test]
fn a_probe_git_fails_ends_the_run_with_its_repo_error_before_any_effect() {
    let fixture = Fixture::new();
    // With no upstream and no `origin/main`, the commits of `web` cannot be counted.
    fixture.git(
        "projects/web",
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];

    let ended = fixture.answering(
        &["alpha/api", "alpha/web", "HEAD~1", "--hard", "--json"],
        "y\n",
    );

    assert!(
        matches!(ended.termination, Termination::Repo(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1);
    assert!(
        ended.stdout.ends_with("Continue? [y/N]: "),
        "an event was written: {}",
        ended.stdout
    );
    assert_eq!(
        [fixture.head("alpha/api"), fixture.head("alpha/web")],
        heads
    );
}

#[test]
fn a_ref_that_reads_as_a_commit_id_is_refused_over_more_than_one_worktree() {
    let fixture = Fixture::new();
    for project in ["api", "web"] {
        fixture.git(
            &format!("projects/{project}"),
            &["branch", "abc1234", "origin/main~1"],
        );
    }
    let both = ["alpha/api", "alpha/web"];
    let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];

    for extra in [&[][..], &["--force"]] {
        let events = fixture
            .reset(&[&both[..], &["abc1234", "--json"], extra].concat())
            .events(1, "ambiguous");

        assert_eq!(
            events[1..],
            [
                row("alpha", "api", "refused-ambiguous-sha", "", None),
                row("alpha", "web", "refused-ambiguous-sha", "", None),
                completed(false),
            ],
            "{extra:?}"
        );
    }
    assert_eq!(
        [fixture.head("alpha/api"), fixture.head("alpha/web")],
        heads
    );

    let one = fixture.reset(&["alpha/api", "abc1234", "--json"]);
    assert!(
        matches!(one.termination, Termination::Success),
        "{:?}",
        one.termination
    );
    assert_ne!(fixture.head("alpha/api"), heads[0]);

    let named = fixture
        .reset(&[&both[..], &["refs/heads/abc1234", "--json"]].concat())
        .events(0, "a branch by its full name");
    assert_eq!(named.len(), 4);
    for worktree in both {
        let branch = fixture.git(worktree, &["rev-parse", "refs/heads/abc1234"]);
        assert_eq!(fixture.head(worktree), branch, "{worktree}");
    }
}

#[test]
fn an_unknown_ref_token_is_refused_before_any_git_call() {
    let fixture = Fixture::new();
    stand_in_git::record(&fixture.tree, "");

    let ended = fixture
        .reset(&["alpha", "origin/{mian}"])
        .wrote_nothing(1, "an unknown token");

    assert!(
        matches!(&ended, Termination::Command(error) if matches!(
            **error,
            CommandError::RefToken(RefTokenError::Unknown { .. })
        )),
        "{ended:?}"
    );
    assert_eq!(stand_in_git::calls(&fixture.tree, &fixture.root), []);
}

/// Each line of `text` parsed as JSON.
#[track_caller]
fn parsed(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).expect("a line of JSON"))
        .collect()
}

#[test]
fn a_hard_reset_of_two_asks_first_and_a_no_or_the_end_of_input_moves_nothing() {
    let question = "This will hard-reset 2 worktree(s): alpha/api, alpha/web\nContinue? [y/N]: ";
    for (stdin, json) in [("n\n", false), ("", false), ("n\n", true), ("", true)] {
        let fixture = Fixture::new();
        let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];
        let mut args = vec!["alpha/api", "alpha/web", "HEAD~1", "--hard"];
        if json {
            args.push("--json");
        }

        let ended = fixture.answering(&args, stdin);

        assert!(
            matches!(
                ended.termination,
                Termination::Aborted { interrupted: false }
            ),
            "{stdin:?}: {:?}",
            ended.termination
        );
        assert_eq!(ended.stdout, question);
        assert_eq!(
            [fixture.head("alpha/api"), fixture.head("alpha/web")],
            heads
        );
    }

    let fixture = Fixture::new();
    let confirmed = fixture.answering(
        &["alpha/api", "alpha/web", "HEAD~1", "--hard", "--json"],
        "y\n",
    );
    let events = confirmed
        .stdout
        .strip_prefix(question)
        .expect("the question ahead of the first event");
    assert_eq!(
        parsed(events).first(),
        Some(&started("HEAD~1", "hard", false))
    );
    assert!(matches!(confirmed.termination, Termination::Success));
}

#[test]
fn one_worktree_a_force_or_a_dry_run_never_asks() {
    for args in [
        &["alpha/api", "HEAD~1", "--hard"][..],
        &["alpha/api", "alpha/web", "HEAD~1", "--hard", "--force"],
        &["alpha/api", "alpha/web", "HEAD~1", "--hard", "--dry-run"],
        &["alpha/api", "alpha/web", "HEAD~1"],
    ] {
        let fixture = Fixture::new();

        let ended = fixture.reset(args);

        ended.assert_success(&format!("{args:?}"));
        assert!(!ended.stdout.contains("Continue?"), "{args:?}");
    }
}

#[test]
fn a_dry_run_reports_the_expanded_ref_and_changes_nothing() {
    for flag in ["--mixed", "--hard"] {
        let fixture = Fixture::new();
        let before = snapshot(&fixture.root);

        let events = fixture
            .reset(&["alpha/*", "origin/{main}~1", flag, "--dry-run", "--json"])
            .events(0, flag);

        assert_eq!(events[0], started("origin/{main}~1", &flag[2..], true));
        assert_eq!(
            events[1..],
            [
                row("alpha", "api", "reset", "origin/main~1", None),
                row("alpha", "web", "reset", "origin/main~1", None),
                row("alpha", "lib", "reset", "origin/main~1", None),
                completed(true),
            ]
        );
        assert_eq!(snapshot(&fixture.root), before, "{flag}");
    }
}

#[test]
fn a_failure_part_way_leaves_the_moved_reports_the_cause_and_does_not_attempt_the_rest() {
    let fixture = Fixture::new();
    let heads = ["alpha/api", "alpha/web", "alpha/lib"].map(|at| fixture.head(at));
    let lock = fixture.git("alpha/web", &["rev-parse", "--git-path", "index.lock"]);
    fs::write(fixture.root.join("alpha/web").join(lock), "").expect("a held lock");

    let events = fixture
        .reset(&["alpha/*", "HEAD~1", "--json"])
        .events(1, "a held lock");

    assert_eq!(
        events[1],
        row("alpha", "api", "reset", "HEAD~1", Some(&heads[0]))
    );
    assert_eq!(events[2]["result"], "failed");
    assert_eq!(events[2]["ref"], "HEAD~1");
    assert_eq!(events[2]["previous"], Value::Null);
    let error = events[2]["error"].as_str().expect("the cause");
    assert!(error.contains("index.lock"), "{error}");
    assert_eq!(
        events[3..],
        [
            row("alpha", "lib", "unattempted", "HEAD~1", None),
            completed(false)
        ]
    );
    assert_ne!(fixture.head("alpha/api"), heads[0]);
    assert_eq!(fixture.head("alpha/web"), heads[1]);
    assert_eq!(fixture.head("alpha/lib"), heads[2]);
}

#[test]
fn the_text_of_a_stopped_run_puts_the_report_on_stderr() {
    let fixture = Fixture::new();
    let lock = fixture.git("alpha/web", &["rev-parse", "--git-path", "index.lock"]);
    fs::write(fixture.root.join("alpha/web").join(lock), "").expect("a held lock");

    let ended = fixture.reset(&["alpha/*", "HEAD~1"]);

    assert!(matches!(ended.termination, Termination::Reported));
    assert!(ended.stdout.starts_with("WORKTREE"), "{}", ended.stdout);
    assert!(
        ended.stderr.starts_with("stopped on alpha/web: ")
            && ended.stderr.contains("moved: alpha/api\n")
            && ended.stderr.ends_with("not attempted: alpha/lib\n"),
        "{}",
        ended.stderr
    );
}

/// A stdout that takes nothing.
struct Gone;

impl Write for Gone {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_stdout_that_cannot_be_written_stops_the_run_before_anything_moves() {
    let fixture = Fixture::new();
    let head = fixture.head("alpha/api");

    let ended = fixture
        .invocation(&["alpha/api", "HEAD~1", "--json"])
        .run_with_stdout(&mut Gone);

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    assert_eq!(fixture.head("alpha/api"), head);
}

/// A stdout that takes every line until the first that reports a worktree.
struct GoneAtTheFirstRow;

impl Write for GoneAtTheFirstRow {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains("repo_reset") {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_stdout_lost_after_a_reset_stops_the_run_before_the_next() {
    let fixture = Fixture::new();
    let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];

    let ended = fixture
        .invocation(&["alpha/api", "alpha/web", "HEAD~1", "--json"])
        .run_with_stdout(&mut GoneAtTheFirstRow);

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    assert_ne!(fixture.head("alpha/api"), heads[0]);
    assert_eq!(fixture.head("alpha/web"), heads[1]);
}

#[test]
fn a_pinned_worktree_stays_and_an_absent_one_is_an_event_before_the_start() {
    let fixture = Fixture::new();
    let pinned = fixture.head("beta/docs");

    let ended = fixture.reset(&["beta/*", "HEAD~1", "--json"]);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    let events = parsed(&ended.stdout);
    assert_eq!(
        events[0],
        json!({"type": "target_missing", "env": "beta", "repo": "lib", "reason": "absent"})
    );
    assert_eq!(events[1], started("HEAD~1", "mixed", false));
    let moved: Vec<&Value> = events[2..events.len() - 1]
        .iter()
        .map(|event| &event["repo"])
        .collect();
    assert_eq!(moved, ["api", "web"]);
    assert!(ended.stderr.contains("beta/lib"), "{}", ended.stderr);
    assert_eq!(fixture.head("beta/docs"), pinned);
}

#[test]
fn patterns_that_match_only_pinned_worktrees_say_nothing_matched() {
    let fixture = Fixture::new();

    let text = fixture.reset(&["alpha/docs", "HEAD~1"]);
    let events = fixture
        .reset(&["alpha/docs", "HEAD~1", "--hard", "--json"])
        .events(0, "nothing matched");

    text.assert_success("nothing matched");
    assert_eq!(text.stdout, "No worktrees matched: alpha/docs\n");
    assert_eq!(events, [started("HEAD~1", "hard", false), completed(true)]);
}

#[test]
fn the_drift_notice_is_written_on_stderr_also_under_json() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("projects/undeclared")).expect("a directory");

    let ended = fixture.reset(&["alpha/api", "HEAD", "--json"]);

    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert!(
        ended.stderr.contains("undeclared") && ended.stderr.lines().count() == 1,
        "{}",
        ended.stderr
    );
    assert_eq!(parsed(&ended.stdout)[0]["type"], "reset_started");
}

#[test]
fn an_inherited_git_dir_does_not_turn_the_reset_on_another_repository() {
    let fixture = Fixture::new();
    let other = fixture.head("beta/web");
    let git_dir = fixture.git("beta/web", &["rev-parse", "--absolute-git-dir"]);
    let target = fixture.git("alpha/api", &["rev-parse", "HEAD~1"]);

    let ended = fixture
        .invocation(&["alpha/api", "HEAD~1", "--hard"])
        .env("GIT_DIR", &git_dir)
        .run();

    ended.assert_success("an inherited GIT_DIR");
    assert_eq!(fixture.head("alpha/api"), target);
    assert_eq!(fixture.head("beta/web"), other);
}

#[test]
fn a_violated_combination_or_shape_is_refused_with_nothing_written() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.root);
    let refused = |args: &[&str]| match fixture.reset(args).wrote_nothing(1, &format!("{args:?}")) {
        Termination::Command(error) => *error,
        other => panic!("{args:?}: {other:?}"),
    };

    assert!(matches!(
        refused(&["alpha", "HEAD", "--soft", "--hard"]),
        CommandError::History(HistoryError::ResetModes)
    ));
    assert!(matches!(
        refused(&["HEAD"]),
        CommandError::Split(SplitError::TooFew { .. })
    ));
    assert!(matches!(
        refused(&["alpha", ""]),
        CommandError::Split(SplitError::EmptyLast { .. })
    ));
    assert!(matches!(
        refused(&["a/b/c", "HEAD"]),
        CommandError::Selection(SelectionError::NotEnvRepo { .. })
    ));
    assert!(matches!(
        refused(&["nosuch", "HEAD"]),
        CommandError::Selection(SelectionError::UnknownEnv { .. })
    ));
    assert_eq!(snapshot(&fixture.root), before);
}
