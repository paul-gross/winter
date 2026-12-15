//! `env clean` through its command, against the host's git in fixture workspaces: what it removes and keeps,
//! when it asks, what it writes and when, and how a run git fails in ends.

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, HistoryError, SelectionError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess, parsed};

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

/// A workspace of the projects of `CONFIG`, whose remotes hold `README` and a `.gitignore` of `*.log`. `alpha`
/// has a worktree of every project and `beta` of every one but `lib`.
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
                (".gitignore".to_owned(), b"*.log\n".to_vec()),
            ],
            ..CommitSpec::default()
        };
        let mut builder = WorkspaceBuilder::new(&tree).config(CONFIG);
        for project in ["api", "web", "lib", "docs"] {
            builder = builder
                .remote(project, vec![first.clone()])
                .project(project)
                .env_worktree("alpha", project);
            if project != "lib" {
                builder = builder.env_worktree("beta", project);
            }
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    /// A fixture whose `alpha/api` holds untracked, ignored, and modified content, and whose `alpha/web` and
    /// pinned `alpha/docs` each hold an untracked file.
    fn littered() -> Self {
        let fixture = Self::new();
        fixture.write("alpha/api/scratch.txt");
        fixture.write("alpha/api/build/out.txt");
        fs::create_dir(fixture.root.join("alpha/api/empty")).expect("a directory");
        fixture.write("alpha/api/keep.log");
        fixture.write("alpha/api/README");
        fixture.write("alpha/web/web.txt");
        fixture.write("alpha/docs/docs.txt");
        fixture
    }

    fn invocation(&self, args: &[&str]) -> InProcess {
        InProcess::new(&[&["env", "clean"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
    }

    fn clean(&self, args: &[&str]) -> Ended {
        self.invocation(args).run()
    }

    fn answering(&self, args: &[&str], stdin: &str) -> Ended {
        self.invocation(args).stdin(stdin.as_bytes()).run()
    }

    fn write(&self, file: &str) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, "content\n").expect("a file");
    }

    fn holds(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }

    /// Puts `gone.txt`, which git can remove, and `locked/held.txt`, which it cannot, into `worktree`.
    fn lock(&self, worktree: &str) -> PathBuf {
        self.write(&format!("{worktree}/gone.txt"));
        self.write(&format!("{worktree}/locked/held.txt"));
        let locked = self.root.join(worktree).join("locked");
        fs::set_permissions(&locked, Permissions::from_mode(0o555)).expect("read only");
        locked
    }

    /// The removals git was asked for, each by the worktree it ran in.
    fn removals(&self) -> Vec<String> {
        stand_in_git::calls(&self.tree, &self.root)
            .into_iter()
            .filter(|(_, args)| args.ends_with("clean -fd"))
            .map(|(cwd, _)| cwd)
            .collect()
    }
}

const API_PATHS: [&str; 3] = ["build/", "empty/", "scratch.txt"];

fn started(dry_run: bool) -> Value {
    json!({"type": "clean_started", "dry_run": dry_run})
}

fn repo(env: &str, repo: &str, paths: &[&str]) -> Value {
    json!({"type": "repo_clean", "env": env, "repo": repo, "count": paths.len(), "paths": paths})
}

fn completed(total: usize) -> Value {
    json!({"type": "clean_completed", "success": true, "total": total})
}

fn assert_aborted(ended: &Ended, subject: &str) {
    assert!(
        matches!(
            ended.termination,
            Termination::Aborted { interrupted: false }
        ),
        "{subject}: {:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 1, "{subject}");
}

#[test]
fn a_dry_run_lists_each_worktree_and_the_totals_and_removes_nothing() {
    let fixture = Fixture::littered();
    let before = snapshot(&fixture.root);

    let ended = fixture.clean(&["alpha", "--dry-run"]);

    ended.assert_success("a dry run");
    assert_eq!(
        ended.stdout,
        "alpha/api (3)\n  build/\n  empty/\n  scratch.txt\nalpha/web (1)\n  web.txt\n\
         would remove 4 path(s) from 2 worktree(s)\nnothing was removed\n"
    );
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn a_force_removes_what_the_dry_run_listed_and_keeps_what_is_ignored_or_tracked() {
    let fixture = Fixture::littered();

    let ended = fixture.clean(&["alpha", "--force"]);

    ended.assert_success("a forced run");
    assert_eq!(
        ended.stdout,
        "alpha/api (3)\n  build/\n  empty/\n  scratch.txt\nalpha/web (1)\n  web.txt\n\
         ✓ removed 4 path(s) from 2 worktree(s)\n"
    );
    for gone in [
        "alpha/api/scratch.txt",
        "alpha/api/build",
        "alpha/api/empty",
        "alpha/web/web.txt",
    ] {
        assert!(!fixture.holds(gone), "{gone}");
    }
    assert!(fixture.holds("alpha/api/keep.log"));
    assert_eq!(
        fs::read_to_string(fixture.root.join("alpha/api/README")).expect("README"),
        "content\n"
    );
}

#[test]
fn without_a_force_every_path_is_shown_and_a_no_or_the_end_of_input_removes_nothing() {
    for (pattern, shown, count) in [
        (
            "alpha",
            "alpha/api (3)\n  build/\n  empty/\n  scratch.txt\nalpha/web (1)\n  web.txt\n",
            "4 untracked path(s) from 2",
        ),
        (
            "alpha/web",
            "alpha/web (1)\n  web.txt\n",
            "1 untracked path(s) from 1",
        ),
    ] {
        for stdin in ["n\n", ""] {
            let fixture = Fixture::littered();
            let before = snapshot(&fixture.root);

            let ended = fixture.answering(&[pattern], stdin);

            assert_aborted(&ended, stdin);
            assert_eq!(
                ended.stdout,
                format!(
                    "{shown}This will remove {count} worktree(s). It cannot be undone.\n\
                     Continue? [y/N]: "
                )
            );
            assert_eq!(snapshot(&fixture.root), before, "{pattern} {stdin:?}");
        }
    }
}

#[test]
fn json_without_a_force_or_a_dry_run_is_refused_before_any_git_call() {
    let fixture = Fixture::littered();
    stand_in_git::record(&fixture.tree, "");

    let ending = fixture
        .clean(&["alpha", "--json"])
        .wrote_nothing(1, "a bare --json");

    assert!(
        matches!(
            &ending,
            Termination::Command(error)
                if matches!(**error, CommandError::History(HistoryError::JsonNeedsForce))
        ),
        "{ending:?}"
    );
    assert!(stand_in_git::calls(&fixture.tree, &fixture.root).is_empty());
}

#[test]
fn nothing_untracked_says_so_without_a_question_and_removes_nothing() {
    let fixture = Fixture::new();
    stand_in_git::record(&fixture.tree, "");

    let text = fixture.clean(&["alpha"]);
    let events = fixture
        .clean(&["alpha/api", "alpha/web", "--force", "--json"])
        .events(0, "nothing to clean");

    text.assert_success("nothing to clean");
    assert_eq!(text.stdout, "Nothing to clean\n");
    assert_eq!(
        events,
        [
            started(false),
            repo("alpha", "api", &[]),
            repo("alpha", "web", &[]),
            completed(0),
        ]
    );
    assert!(fixture.removals().is_empty());
}

#[test]
fn a_pattern_that_matches_nothing_writes_its_one_line() {
    let fixture = Fixture::littered();

    let text = fixture.clean(&["alpha/nomatch*"]);
    let events = fixture
        .clean(&["alpha/nomatch*", "--dry-run", "--json"])
        .events(0, "nothing matched");

    text.assert_success("nothing matched");
    assert_eq!(text.stdout, "No worktrees matched: alpha/nomatch*\n");
    assert_eq!(events, [started(true), completed(0)]);
}

#[test]
fn json_writes_the_start_each_worktree_and_the_total() {
    let fixture = Fixture::littered();

    let events = fixture
        .clean(&["alpha", "--json", "--force"])
        .events(0, "a forced run");

    assert_eq!(
        events,
        [
            started(false),
            repo("alpha", "api", &API_PATHS),
            repo("alpha", "web", &["web.txt"]),
            repo("alpha", "lib", &[]),
            completed(4),
        ]
    );
}

/// A stdout that hands each write to a closure.
struct Watching<F: FnMut(&str)> {
    seen: String,
    on_write: F,
}

impl<F: FnMut(&str)> Write for Watching<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(bytes);
        self.seen.push_str(&text);
        (self.on_write)(&text);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_worktrees_paths_are_on_stdout_before_the_next_worktree_is_cleaned() {
    let fixture = Fixture::littered();
    stand_in_git::record(&fixture.tree, "");
    let mut removals_at_each_row = Vec::new();
    let mut stdout = Watching {
        seen: String::new(),
        on_write: |text: &str| {
            if text.contains("repo_clean") {
                removals_at_each_row.push(fixture.removals());
            }
        },
    };

    let ended = fixture
        .invocation(&["alpha/api", "alpha/web", "--force", "--json"])
        .run_with_stdout(&mut stdout);

    ended.assert_success("a forced run");
    drop(stdout);
    assert_eq!(
        removals_at_each_row,
        [
            vec!["alpha/api".to_owned()],
            vec!["alpha/api".to_owned(), "alpha/web".to_owned()]
        ]
    );
}

#[test]
fn a_worktrees_text_listing_is_written_before_the_next_worktree_is_cleaned() {
    let fixture = Fixture::littered();
    stand_in_git::record(&fixture.tree, "");
    let mut removals_at_each_listing = Vec::new();
    let mut stdout = Watching {
        seen: String::new(),
        on_write: |text: &str| {
            if text.starts_with("alpha/") {
                removals_at_each_listing.push(fixture.removals());
            }
        },
    };

    let ended = fixture
        .invocation(&["alpha/api", "alpha/web", "--force"])
        .run_with_stdout(&mut stdout);

    ended.assert_success("a forced run");
    drop(stdout);
    assert_eq!(
        removals_at_each_listing,
        [
            vec!["alpha/api".to_owned()],
            vec!["alpha/api".to_owned(), "alpha/web".to_owned()]
        ]
    );
}

#[test]
fn a_dry_run_under_a_force_removes_nothing() {
    let fixture = Fixture::littered();
    let before = snapshot(&fixture.root);
    stand_in_git::record(&fixture.tree, "");

    let events = fixture
        .clean(&["alpha", "--force", "--dry-run", "--json"])
        .events(0, "a forced dry run");

    assert_eq!(
        events,
        [
            started(true),
            repo("alpha", "api", &API_PATHS),
            repo("alpha", "web", &["web.txt"]),
            repo("alpha", "lib", &[]),
            completed(4),
        ]
    );
    assert!(fixture.removals().is_empty());
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn a_dry_run_whose_second_listing_fails_stops_without_saying_anything_is_gone() {
    let fixture = Fixture::littered();
    let before = snapshot(&fixture.root);
    let listed = fixture.tree.root().join("web-listed");
    // The first listing of `alpha/web` is git's own, and the one after it fails.
    stand_in_git::record(
        &fixture.tree,
        &format!(
            "case \"$(pwd) $*\" in */alpha/web*'clean -nd')\n\
             if test -e '{0}'; then echo broken >&2; exit 128; fi\n\
             : >'{0}' ;;\n\
             esac",
            listed.display()
        ),
    );

    let ended = fixture.clean(&["alpha", "--dry-run"]);

    ended.assert_reported("a failed second listing");
    let out = &ended.stdout;
    assert!(
        out.contains("would remove 3 path(s) from 1 worktree(s)\n"),
        "{out}"
    );
    assert!(out.contains("stopped on alpha/web: "), "{out}");
    assert!(out.ends_with("not reached: alpha/lib\n"), "{out}");
    assert!(!out.contains("gone for good"), "{out}");
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn a_file_created_after_the_question_is_removed_and_named() {
    let fixture = Fixture::littered();
    let late = fixture.root.join("alpha/api/late.txt");
    let mut stdout = Watching {
        seen: String::new(),
        on_write: |text: &str| {
            if text.ends_with("[y/N]: ") {
                fs::write(&late, "late\n").expect("a file");
            }
        },
    };

    let ended = fixture
        .invocation(&["alpha/api"])
        .stdin(b"y\n")
        .run_with_stdout(&mut stdout);

    ended.assert_success("a confirmed run");
    let (preview, result) = stdout
        .seen
        .split_once("Continue? [y/N]: ")
        .expect("the question");
    assert!(!preview.contains("late.txt"), "{preview}");
    assert!(result.contains("  late.txt\n"), "{result}");
    assert!(!late.exists());
}

#[test]
fn a_failure_part_way_keeps_what_was_removed_and_does_not_reach_the_rest() {
    for json in [true, false] {
        let fixture = Fixture::new();
        fixture.write("alpha/api/a.txt");
        let locked = fixture.lock("alpha/web");
        fixture.write("alpha/lib/c.txt");
        let mut args = vec!["alpha", "--force"];
        if json {
            args.push("--json");
        }

        let ended = fixture.clean(&args);
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).expect("writable");

        ended.assert_reported("a failure");
        assert!(!fixture.holds("alpha/api/a.txt"));
        assert!(!fixture.holds("alpha/web/gone.txt"));
        assert!(fixture.holds("alpha/web/locked/held.txt"));
        assert!(fixture.holds("alpha/lib/c.txt"));
        if json {
            let events = parsed(&ended.stdout);
            assert_eq!(
                events[1..3],
                [
                    repo("alpha", "api", &["a.txt"]),
                    repo("alpha", "web", &["gone.txt"])
                ]
            );
            assert_eq!(events.len(), 4);
            assert_eq!(events[3]["success"], false);
            assert_eq!(events[3]["total"], 2);
            let failure = &events[3]["failure"];
            assert_eq!(failure["env"], "alpha");
            assert_eq!(failure["repo"], "web");
            let message = failure["message"].as_str().expect("a message");
            assert!(message.contains("held.txt"), "{message}");
            assert_eq!(
                failure["unattempted"],
                json!([{"env": "alpha", "repo": "lib"}])
            );
        } else {
            let out = &ended.stdout;
            assert!(out.contains("alpha/web (1)\n  gone.txt\n"), "{out}");
            assert!(
                out.contains("removed 2 path(s) from 2 worktree(s)\n"),
                "{out}"
            );
            assert!(out.contains("stopped on alpha/web: "), "{out}");
            assert!(
                out.ends_with("the paths listed above are gone for good\nnot reached: alpha/lib\n"),
                "{out}"
            );
            assert!(!out.contains('✓'), "{out}");
            assert_eq!(ended.stderr, "");
        }
    }
}

#[test]
fn a_listing_that_fails_ends_the_run_before_anything_is_removed() {
    let fixture = Fixture::littered();
    stand_in_git::record(
        &fixture.tree,
        "case \"$(pwd) $*\" in */alpha/web*'clean -nd') echo broken >&2; exit 128 ;; esac",
    );

    let ended = fixture.clean(&["alpha", "--force"]);

    assert!(
        matches!(ended.termination, Termination::Repo(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
    assert!(fixture.holds("alpha/api/scratch.txt"));
    assert!(fixture.removals().is_empty());
}

/// A stdout that takes every line until the first that reports a worktree.
struct GoneAtTheFirstRow;

impl Write for GoneAtTheFirstRow {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains("repo_clean") {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_stdout_lost_after_a_removal_stops_the_run_before_the_next() {
    let fixture = Fixture::littered();

    let ended = fixture
        .invocation(&["alpha", "--force", "--json"])
        .run_with_stdout(&mut GoneAtTheFirstRow);

    assert!(
        matches!(ended.termination, Termination::BrokenPipe),
        "{:?}",
        ended.termination
    );
    assert!(!fixture.holds("alpha/api/scratch.txt"));
    assert!(fixture.holds("alpha/web/web.txt"));
}

#[test]
fn a_pinned_worktree_keeps_its_files_and_an_absent_one_is_an_event_before_the_start() {
    let fixture = Fixture::littered();
    fixture.write("beta/docs/pinned.txt");
    fs::remove_dir_all(fixture.root.join("beta/web")).expect("a removal");

    let pinned = fixture.clean(&["alpha/d*", "--force"]);
    let ended = fixture.clean(&["beta", "--force", "--json"]);

    pinned.assert_success("only pinned");
    assert_eq!(pinned.stdout, "No worktrees matched: alpha/d*\n");
    assert!(fixture.holds("alpha/docs/docs.txt"));
    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}",
        ended.termination
    );
    assert_eq!(
        parsed(&ended.stdout),
        [
            json!({"type": "target_missing", "env": "beta", "repo": "web", "reason": "absent"}),
            json!({"type": "target_missing", "env": "beta", "repo": "lib", "reason": "absent"}),
            started(false),
            repo("beta", "api", &[]),
            completed(0),
        ]
    );
    assert!(fixture.holds("beta/docs/pinned.txt"));
}

#[test]
fn the_drift_notice_is_written_on_stderr_also_under_json() {
    let fixture = Fixture::littered();
    fs::create_dir(fixture.root.join("projects/undeclared")).expect("a directory");

    let ended = fixture.clean(&["alpha/web", "--force", "--json"]);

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
    assert_eq!(parsed(&ended.stdout)[0], started(false));
}

#[test]
fn an_inherited_git_dir_does_not_turn_the_removal_on_another_repository() {
    let fixture = Fixture::littered();
    fixture.write("beta/web/bystander.txt");
    let git = Git::new(&fixture.tree).expect("git");
    let git_dir = git
        .run(
            &fixture.root.join("beta/web"),
            &["rev-parse", "--absolute-git-dir"],
        )
        .expect("the git directory");

    let work_tree = fixture.root.join("beta/web");

    let ended = fixture
        .invocation(&["alpha/web", "--force"])
        .env("GIT_DIR", git_dir.trim_end())
        .env("GIT_WORK_TREE", work_tree.to_str().expect("a UTF-8 path"))
        .run();

    ended.assert_success("an inherited GIT_DIR");
    assert!(!fixture.holds("alpha/web/web.txt"));
    assert!(fixture.holds("beta/web/bystander.txt"));
}

#[test]
fn an_unknown_environment_and_a_wrong_shape_are_refused_with_nothing_written() {
    let fixture = Fixture::littered();
    let before = snapshot(&fixture.root);
    let refused = |args: &[&str]| match fixture.clean(args).wrote_nothing(1, &format!("{args:?}")) {
        Termination::Command(error) => *error,
        other => panic!("{args:?}: {other:?}"),
    };

    assert!(matches!(
        refused(&["a/b/c", "--force"]),
        CommandError::Selection(SelectionError::NotEnvRepo { .. })
    ));
    assert!(matches!(
        refused(&["nosuch", "--force"]),
        CommandError::Selection(SelectionError::UnknownEnv { .. })
    ));
    assert_eq!(snapshot(&fixture.root), before);
}
