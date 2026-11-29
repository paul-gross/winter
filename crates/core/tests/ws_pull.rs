//! `ws pull`: source checkouts, worktrees, and standalones cloned from fixture remotes, run through the host's
//! git, asserting the events, the rows of both streams, each checkout's refs, and the lock.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{CommandError, PullModeError, ScopeError, Termination};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const HINT: &str = "retry with --merge or --rebase, or resolve with raw git";

const PROJECTS: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n";

/// A workspace of the projects `api` and `web`, each with a worktree in `alpha` and `beta` that tracks
/// `origin/main`, and of the standalone `lib`, which declares `reference` as its pin when one is given.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with(PROJECTS, None)
    }

    fn pinned(reference: &str) -> Self {
        Self::with(PROJECTS, Some(reference))
    }

    fn with(projects: &str, reference: Option<&str>) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let envs = ["alpha", "beta"];
        let pin =
            reference.map_or_else(String::new, |reference| format!("ref = \"{reference}\"\n"));
        let config = format!("{projects}\n[[standalone_repository]]\nname = \"lib\"\n{pin}");
        let seed = CommitSpec {
            tag: Some("v1".to_owned()),
            ..commit("seed", "README")
        };
        let root = WorkspaceBuilder::new(&tree)
            .config(&config)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs)
            .remote("lib", vec![seed])
            .build()
            .expect("a workspace")
            .root;
        let fixture = Self { tree, root };
        fixture
            .git_support()
            .clone_remote("lib", &fixture.root.join("lib"))
            .expect("a clone");
        for env in envs {
            for repo in ["api", "web"] {
                fixture.track(&format!("{env}/{repo}"), "origin/main");
            }
        }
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

    fn head(&self, repository: &str) -> String {
        self.git(repository, &["rev-parse", "HEAD"])
    }

    fn track(&self, worktree: &str, upstream: &str) {
        let upstream = format!("--set-upstream-to={upstream}");
        self.git(worktree, &["branch", "--quiet", &upstream]);
    }

    /// Adds a commit of `file` to the main branch of the remote `name`, made elsewhere.
    fn push(&self, name: &str, file: &str) -> String {
        self.git_support()
            .push_to_remote(name, &commit("more", file))
            .expect("a commit")
    }

    /// Adds a commit to the branch `branch` of the remote `name`, made elsewhere.
    fn push_branch(&self, name: &str, branch: &str) -> String {
        let spec = CommitSpec {
            branch: Some(branch.to_owned()),
            ..commit(branch, branch)
        };
        self.git_support()
            .push_to_remote(name, &spec)
            .expect("a commit")
    }

    /// Makes a commit on the checked-out branch of `repository`.
    fn commit_locally(&self, repository: &str, file: &str) {
        self.git_support()
            .commit(&self.root.join(repository), &commit("local", file))
            .expect("a commit");
    }

    fn write(&self, relative: &str, text: &str) {
        fs::write(self.root.join(relative), text).expect("a file");
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root.join(relative)).unwrap_or_default()
    }

    /// Points `origin` of `repository` at a path that holds no repository.
    fn lose_remote(&self, repository: &str) {
        let gone = self.tree.root().join("remotes").join("gone.git");
        self.git(
            repository,
            &["remote", "set-url", "origin", &gone.to_string_lossy()],
        );
    }

    /// A stand-in git that notes the working directory and the arguments of each call, then runs the host's.
    fn record_git(&self) {
        let stub = self.tree.root().join("bin/git");
        let text = format!(
            "#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\nprintf '%s|%s\\n' \"$(pwd)\" \"$*\" >>'{}'\n\
             exec git \"$@\"\n",
            self.calls_file().display()
        );
        fs::write(&stub, text).expect("a stand-in git");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
    }

    fn calls_file(&self) -> PathBuf {
        self.tree.root().join("git-calls")
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.calls_file()).unwrap_or_default()
    }

    fn pull(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "pull"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    /// The events of a `--json` run with `args`, and its ending.
    fn events(&self, args: &[&str]) -> (Vec<Value>, Ended) {
        let ended = self.pull(&[&["--json"], args].concat());
        let events = ended
            .stdout
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        (events, ended)
    }
}

fn commit(message: &str, file: &str) -> CommitSpec {
    CommitSpec {
        message: message.to_owned(),
        files: vec![(file.to_owned(), format!("{message}\n").into_bytes())],
        ..CommitSpec::default()
    }
}

fn started() -> Value {
    json!({"type": "pull_started"})
}

fn completed(success: bool) -> Value {
    json!({"type": "pull_completed", "success": success})
}

fn synced(scope: &str, repo: &str, result: &str, commits: u64) -> Value {
    json!({
        "type": "repo_synced", "scope": scope, "repo": repo, "result": result,
        "commits": commits, "ahead": 0, "behind": 0, "pin_ref": "",
    })
}

/// The `repo_synced` event of the target `scope`/`repo`.
#[track_caller]
fn target<'e>(events: &'e [Value], scope: &str, repo: &str) -> &'e Value {
    events
        .iter()
        .find(|event| {
            event["type"] == "repo_synced" && event["scope"] == scope && event["repo"] == repo
        })
        .unwrap_or_else(|| panic!("no {scope}/{repo} in {events:?}"))
}

#[track_caller]
fn succeeded(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Success),
        "{:?}: {}{}",
        ended.termination,
        ended.stdout,
        ended.stderr
    );
}

#[track_caller]
fn reported(ended: &Ended) {
    assert!(
        matches!(ended.termination, Termination::Reported),
        "{:?}: {}{}",
        ended.termination,
        ended.stdout,
        ended.stderr
    );
    assert_eq!(ended.termination.exit_code(), 1);
}

#[test]
fn a_worktree_behind_its_upstream_fast_forwards() {
    let fixture = Fixture::new();
    let pushed = fixture.push("api", "more.txt");

    let (events, ended) = fixture.events(&["alpha/api"]);

    succeeded(&ended);
    assert_eq!(ended.stderr, "");
    assert_eq!(
        events,
        [
            started(),
            synced("alpha", "api", "fast_forwarded", 1),
            completed(true)
        ]
    );
    assert_eq!(fixture.head("alpha/api"), pushed);
    assert_eq!(fixture.head("projects/api"), pushed);

    let text = fixture.pull(&["alpha/api"]);

    succeeded(&text);
    assert_eq!(
        text.stdout,
        "→ pulling\n[alpha/api] up_to_date (+0)\n\n✓ pull complete\n"
    );
    assert_eq!(
        text.announced,
        Some(vec!["ws".to_owned(), "pull".to_owned()])
    );
}

#[test]
fn two_worktrees_of_one_environment_each_integrate_their_own_upstream() {
    let fixture = Fixture::new();
    let api = fixture.push_branch("api", "one");
    let web = fixture.push_branch("web", "two");
    fixture.git("projects/api", &["fetch", "--quiet", "origin"]);
    fixture.git("projects/web", &["fetch", "--quiet", "origin"]);
    fixture.track("alpha/api", "origin/one");
    fixture.track("alpha/web", "origin/two");

    let (events, ended) = fixture.events(&["alpha"]);

    succeeded(&ended);
    assert_eq!(target(&events, "alpha", "api")["result"], "fast_forwarded");
    assert_eq!(target(&events, "alpha", "web")["result"], "fast_forwarded");
    assert_eq!(fixture.head("alpha/api"), api);
    assert_eq!(fixture.head("alpha/web"), web);
}

#[test]
fn a_pinned_worktree_integrates_the_main_branch_of_origin() {
    let projects = PROJECTS.replace("name = \"web\"\n", "name = \"web\"\npinned = true\n");
    let fixture = Fixture::with(&projects, None);
    fixture.push_branch("web", "other");
    fixture.git("projects/web", &["fetch", "--quiet", "origin"]);
    fixture.track("alpha/web", "origin/other");
    let pushed = fixture.push("web", "more.txt");

    let (events, ended) = fixture.events(&["alpha/web"]);

    succeeded(&ended);
    assert_eq!(target(&events, "alpha", "web")["result"], "fast_forwarded");
    assert_eq!(fixture.head("alpha/web"), pushed);
}

#[test]
fn a_worktree_with_no_upstream_or_an_unfetched_one_is_left_alone_and_succeeds() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["branch", "--quiet", "--unset-upstream"]);
    fixture.git(
        "alpha/web",
        &["config", "branch.alpha.merge", "refs/heads/never"],
    );
    fixture.git("beta/web", &["checkout", "--quiet", "--detach"]);
    let heads = [fixture.head("alpha/api"), fixture.head("alpha/web")];
    fixture.push("api", "more.txt");
    fixture.push("web", "more.txt");

    let (events, ended) = fixture.events(&["alpha", "beta/web"]);

    succeeded(&ended);
    for (env, repo) in [("alpha", "api"), ("alpha", "web"), ("beta", "web")] {
        assert_eq!(
            *target(&events, env, repo),
            synced(env, repo, "no_upstream", 0)
        );
    }
    assert_eq!(
        [fixture.head("alpha/api"), fixture.head("alpha/web")],
        heads
    );

    let text = fixture.pull(&["alpha/api"]);

    succeeded(&text);
    assert!(text.stdout.contains("[alpha/api] no upstream\n"));
}

#[test]
fn a_diverged_worktree_is_reported_with_the_hint_and_merges_or_rebases_when_asked() {
    for (option, result) in [("--merge", "merged"), ("--rebase", "rebased")] {
        let fixture = Fixture::new();
        fixture.commit_locally("alpha/api", "local.txt");
        let local = fixture.head("alpha/api");
        fixture.push("api", "more.txt");

        let (events, ended) = fixture.events(&["alpha/api"]);

        reported(&ended);
        let diverged = target(&events, "alpha", "api");
        assert_eq!(diverged["result"], "diverged");
        assert_eq!(
            (&diverged["ahead"], &diverged["behind"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(events.last(), Some(&completed(false)));
        assert!(!ended.stdout.contains(HINT), "{}", ended.stdout);
        assert_eq!(fixture.head("alpha/api"), local);

        let text = fixture.pull(&["alpha/api"]);

        reported(&text);
        assert_eq!(text.stdout, format!("→ pulling\n{HINT}\n"));
        assert_eq!(
            text.stderr,
            "[alpha/api] diverged: +1/-1\n\n✗ pull had errors\n"
        );

        let (events, ended) = fixture.events(&[option, "alpha/api"]);

        succeeded(&ended);
        assert_eq!(
            *target(&events, "alpha", "api"),
            synced("alpha", "api", result, 1)
        );
        assert_eq!(fixture.read("alpha/api/more.txt"), "more\n");
        assert_eq!(fixture.read("alpha/api/local.txt"), "local\n");
    }
}

#[test]
fn a_dirty_worktree_is_blocked_and_autostash_carries_the_changes_through() {
    let fixture = Fixture::new();
    fixture.write("alpha/api/README", "edited\n");
    let head = fixture.head("alpha/api");
    let pushed = fixture.push("api", "README");

    let (events, ended) = fixture.events(&["alpha/api"]);

    reported(&ended);
    assert_eq!(
        *target(&events, "alpha", "api"),
        synced("alpha", "api", "dirty_blocked", 0)
    );
    assert_eq!(fixture.head("alpha/api"), head);
    assert_eq!(fixture.read("alpha/api/README"), "edited\n");

    // The saved change conflicts with what was integrated, so it stays in the stash.
    let (events, ended) = fixture.events(&["--autostash", "alpha/api"]);

    reported(&ended);
    assert_eq!(
        target(&events, "alpha", "api")["result"],
        "autostash_failed"
    );
    assert!(
        ended.stderr.contains("integration failed for api"),
        "{}",
        ended.stderr
    );
    assert_eq!(fixture.head("alpha/api"), pushed);
    assert_ne!(fixture.git("alpha/api", &["stash", "list"]), "");

    // A change that does not conflict is put back.
    fixture.write("beta/web/untouched", "mine\n");
    fixture.git("beta/web", &["add", "untouched"]);
    fixture.push("web", "more.txt");

    let (events, ended) = fixture.events(&["--autostash", "beta/web"]);

    succeeded(&ended);
    assert_eq!(target(&events, "beta", "web")["result"], "fast_forwarded");
    assert_eq!(fixture.read("beta/web/untouched"), "mine\n");
}

#[test]
fn a_failed_refresh_is_reported_and_the_worktrees_still_integrate_what_is_local() {
    let fixture = Fixture::new();
    let pushed = fixture.push("api", "more.txt");
    fixture.git("projects/api", &["fetch", "--quiet", "origin"]);
    fixture.lose_remote("projects/api");

    let (events, ended) = fixture.events(&["*/api"]);

    reported(&ended);
    assert_eq!(events.len(), 5, "{events:?}");
    assert_eq!(events[1]["type"], "refresh_failed");
    assert_eq!(events[1]["scope"], "project");
    assert_eq!(events[1]["repo"], "api");
    let error = events[1]["error"].as_str().expect("an error");
    assert!(error.starts_with("fetch failed for api\n"), "{error}");
    assert_eq!(events[2], synced("alpha", "api", "fast_forwarded", 1));
    assert_eq!(events[3], synced("beta", "api", "fast_forwarded", 1));
    assert_eq!(events[4], completed(false));
    assert_eq!(fixture.head("alpha/api"), pushed);

    let text = fixture.pull(&["alpha/api"]);

    reported(&text);
    assert!(
        text.stderr
            .starts_with("[project/api] refresh failed: fetch failed for api\n"),
        "{}",
        text.stderr
    );
    assert!(!text.stdout.contains(HINT), "{}", text.stdout);
}

#[test]
fn a_source_checkout_off_its_main_branch_is_warned_and_its_worktrees_integrate() {
    let fixture = Fixture::new();
    fixture.git("projects/api", &["checkout", "--quiet", "-b", "side"]);
    let pushed = fixture.push("api", "more.txt");

    let (events, ended) = fixture.events(&["alpha/api"]);

    succeeded(&ended);
    assert_eq!(events[1]["type"], "source_checkout_warning");
    assert_eq!(events[1]["repo"], "api");
    assert_eq!(events[2], synced("alpha", "api", "fast_forwarded", 1));
    assert_eq!(fixture.head("alpha/api"), pushed);
}

#[test]
fn a_held_lock_fails_its_worktree_alone_with_gits_cause() {
    let fixture = Fixture::new();
    let head = fixture.head("alpha/api");
    let pushed = fixture.push("api", "more.txt");
    fixture.write("projects/api/.git/worktrees/api/index.lock", "");

    let (events, ended) = fixture.events(&["*/api"]);

    reported(&ended);
    assert_eq!(
        *target(&events, "alpha", "api"),
        synced("alpha", "api", "error", 0)
    );
    assert_eq!(target(&events, "beta", "api")["result"], "fast_forwarded");
    assert!(
        ended.stderr.contains("index.lock': File exists"),
        "{}",
        ended.stderr
    );
    assert_eq!(fixture.head("alpha/api"), head);
    assert_eq!(fixture.head("beta/api"), pushed);
}

#[test]
fn a_checkout_git_does_not_accept_is_an_error_and_the_enclosing_repository_is_left() {
    for (env, repo, checkout, args) in [
        ("alpha", "api", "alpha/api", "alpha/api"),
        ("standalone", "lib", "lib", "--standalone"),
    ] {
        // Git dies at a gitfile that leads nowhere, and searches the directories above a git directory
        // with an empty HEAD.
        for walks_up in [false, true] {
            let fixture = Fixture::new();
            let git = fixture.git_support();
            let scratch = fixture.tree.root().join("enclosing");
            git.init(&scratch, "main").expect("a repository");
            fs::rename(scratch.join(".git"), fixture.root.join(".git")).expect("a rename");
            git.commit(&fixture.root, &commit("root", "root.txt"))
                .expect("a commit");
            let head = fixture.head(".");
            let dot_git = fixture.root.join(checkout).join(".git");
            if walks_up {
                if dot_git.is_dir() {
                    fs::remove_dir_all(&dot_git).expect("a removal");
                } else {
                    fs::remove_file(&dot_git).expect("a removal");
                }
                for part in ["objects", "refs"] {
                    fs::create_dir_all(dot_git.join(part)).expect("a directory");
                }
                // Git does not accept it, and the selection still takes it for a repository.
                fs::write(dot_git.join("HEAD"), "").expect("a file");
            } else {
                if dot_git.is_dir() {
                    fs::remove_dir_all(&dot_git).expect("a removal");
                }
                fs::write(&dot_git, "gitdir: /nowhere\n").expect("a file");
            }
            fixture.record_git();

            let (events, ended) = fixture.events(&[args]);

            reported(&ended);
            assert_eq!(
                *target(&events, env, repo),
                synced(env, repo, "error", 0),
                "{walks_up}"
            );
            assert!(
                ended.stderr.contains("is not a git repository"),
                "{}",
                ended.stderr
            );
            let calls = fixture.calls();
            for moving in ["fetch", "merge"] {
                assert!(!calls.contains(&format!("{checkout}|{moving}")), "{calls}");
            }
            assert_eq!(fixture.head("."), head);
        }
    }
}

#[test]
fn a_standalone_is_rebased_and_autostashed_as_asked() {
    let fixture = Fixture::new();
    fixture.commit_locally("lib", "local.txt");
    fixture.push("lib", "more.txt");
    fixture.write("lib/README", "edited\n");

    let (events, ended) = fixture.events(&["--standalone", "--rebase"]);

    reported(&ended);
    assert_eq!(
        target(&events, "standalone", "lib")["result"],
        "dirty_blocked"
    );

    let (events, ended) = fixture.events(&["--standalone", "--rebase", "--autostash"]);

    succeeded(&ended);
    assert_eq!(target(&events, "standalone", "lib")["result"], "rebased");
    assert_eq!(fixture.git("lib", &["rev-list", "--merges", "HEAD"]), "");
    assert_eq!(fixture.read("lib/README"), "edited\n");
}

#[test]
fn a_branch_pin_is_rebased_and_autostashed_as_asked() {
    let fixture = Fixture::pinned("main");
    fixture.commit_locally("lib", "local.txt");
    fixture.push("lib", "more.txt");
    fixture.write("lib/README", "edited\n");

    let (events, ended) = fixture.events(&["--standalone", "--rebase", "--autostash"]);

    succeeded(&ended);
    assert_eq!(target(&events, "standalone", "lib")["result"], "rebased");
    assert_eq!(fixture.git("lib", &["rev-list", "--merges", "HEAD"]), "");
    assert_eq!(fixture.read("lib/README"), "edited\n");
    assert_eq!(fixture.git("lib", &["stash", "list"]), "");
}

#[test]
fn a_standalone_pinned_at_a_tag_is_held_and_does_not_move() {
    let fixture = Fixture::pinned("v1");
    let head = fixture.head("lib");
    fixture.push("lib", "more.txt");

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
    let held = target(&events, "standalone", "lib");
    assert_eq!(
        (&held["result"], &held["pin_ref"]),
        (&json!("held_pin"), &json!("v1"))
    );
    assert_eq!(fixture.head("lib"), head);

    let text = fixture.pull(&["--standalone"]);

    assert_eq!(
        text.stdout,
        "→ pulling\n[standalone/lib] held @ v1\n\n✓ pull complete\n"
    );
}

#[test]
fn a_branch_pin_that_fast_forwards_is_re_pinned_and_its_lock_record_advances() {
    let fixture = Fixture::pinned("main");
    let pushed = fixture.push("lib", "more.txt");

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
    let re_pinned = target(&events, "standalone", "lib");
    assert_eq!(re_pinned["result"], "re_pinned");
    assert_eq!(re_pinned["pin_ref"], json!(&pushed[..8]));
    assert_eq!(re_pinned["commits"], json!(0));
    assert_eq!(fixture.head("lib"), pushed);
    let lock = fixture.read(".winter/config.lock");
    assert!(lock.contains(&pushed), "{lock}");
}

#[test]
fn a_diverged_branch_pin_merges_when_asked_and_leaves_the_lock_and_a_dirty_one_is_a_pin_error() {
    let fixture = Fixture::pinned("main");
    fixture.commit_locally("lib", "local.txt");
    fixture.push("lib", "more.txt");

    let (events, ended) = fixture.events(&["--standalone"]);

    reported(&ended);
    assert_eq!(target(&events, "standalone", "lib")["result"], "diverged");

    let (events, ended) = fixture.events(&["--standalone", "--merge"]);

    succeeded(&ended);
    assert_eq!(
        *target(&events, "standalone", "lib"),
        synced("standalone", "lib", "merged", 1)
    );
    assert_eq!(fixture.read(".winter/config.lock"), "");

    fixture.write("lib/README", "edited\n");

    let (events, ended) = fixture.events(&["--standalone"]);

    reported(&ended);
    let refused = target(&events, "standalone", "lib");
    assert_eq!(refused["result"], "pin_error");
    let reason = refused["pin_ref"].as_str().expect("a reason");
    assert!(reason.contains("uncommitted changes"), "{reason}");
}

#[test]
fn a_standalone_without_a_ref_integrates_its_upstream_and_fails_without_one_or_its_commit() {
    let fixture = Fixture::new();
    let pushed = fixture.push("lib", "more.txt");

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
    assert_eq!(
        *target(&events, "standalone", "lib"),
        synced("standalone", "lib", "fast_forwarded", 1)
    );
    assert_eq!(fixture.head("lib"), pushed);

    fixture.git("lib", &["config", "branch.main.merge", "refs/heads/never"]);

    let (events, ended) = fixture.events(&["--standalone"]);

    reported(&ended);
    assert_eq!(
        target(&events, "standalone", "lib")["result"],
        "missing_ref"
    );

    fixture.git("lib", &["config", "--unset", "branch.main.merge"]);

    let text = fixture.pull(&["--standalone"]);

    reported(&text);
    assert_eq!(
        text.stderr,
        "[standalone/lib] no upstream\n\n✗ pull had errors\n"
    );
}

#[test]
fn a_standalone_whose_fetch_fails_is_reported_and_still_integrated() {
    let fixture = Fixture::new();
    let pushed = fixture.push("lib", "more.txt");
    fixture.git("lib", &["fetch", "--quiet", "origin"]);
    fixture.lose_remote("lib");

    let (events, ended) = fixture.events(&["--standalone"]);

    reported(&ended);
    assert_eq!(events[1]["type"], "refresh_failed");
    assert_eq!(events[1]["scope"], "standalone");
    assert_eq!(events[2], synced("standalone", "lib", "fast_forwarded", 1));
    assert_eq!(fixture.head("lib"), pushed);
}

#[test]
fn all_pulls_the_matched_worktrees_and_the_standalones() {
    let fixture = Fixture::new();
    fixture.push("api", "more.txt");
    fixture.push("lib", "more.txt");

    let (events, ended) = fixture.events(&["--all", "alpha/api"]);

    succeeded(&ended);
    assert_eq!(target(&events, "alpha", "api")["result"], "fast_forwarded");
    assert_eq!(
        target(&events, "standalone", "lib")["result"],
        "fast_forwarded"
    );
    assert_eq!(events.len(), 4, "{events:?}");
}

#[test]
fn an_absent_standalone_is_warned_named_in_an_event_and_given_no_git() {
    let fixture = Fixture::new();
    fs::remove_dir_all(fixture.root.join("lib")).expect("a removal");
    fixture.record_git();

    let (events, ended) = fixture.events(&["--standalone"]);

    succeeded(&ended);
    assert_eq!(
        events,
        [json!({
            "type": "target_missing", "env": "standalone", "repo": "lib", "reason": "absent",
        })]
    );
    assert_eq!(
        ended.stderr,
        "warning: standalone/lib — missing on disk (run `winter ws init`)\n"
    );
    assert_eq!(fixture.calls(), "");

    let text = fixture.pull(&["--standalone"]);

    succeeded(&text);
    assert_eq!(text.stdout, "Nothing to pull\n");
}

#[test]
fn the_refused_arguments_write_nothing_and_start_no_git() {
    let fixture = Fixture::new();
    fixture.record_git();

    let scope = fixture.pull(&["--standalone", "alpha"]);
    let modes = fixture.pull(&["--merge", "--rebase", "a/b/c"]);

    assert!(
        matches!(
            &scope.termination,
            Termination::Command(error)
                if matches!(**error, CommandError::Scope(ScopeError::PatternsWithStandalone))
        ),
        "{:?}",
        scope.termination
    );
    assert!(
        matches!(
            &modes.termination,
            Termination::Command(error)
                if matches!(**error, CommandError::PullMode(PullModeError::MoreThanOne))
        ),
        "{:?}",
        modes.termination
    );
    assert_eq!((scope.stdout.as_str(), modes.stdout.as_str()), ("", ""));
    assert_eq!(fixture.calls(), "");
}
